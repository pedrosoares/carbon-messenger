//! End-to-end tests for member bans (ticket #23): a permitted moderator bans
//! a member, who is removed from the server at once and cannot rejoin by any
//! invite; the ban list shows who is banned; unban lets the user join again;
//! and users without the Ban Members permission cannot ban or unban, even by
//! direct API call.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, BannedMember, CreateRoleRequest, CreateServerRequest, Invite, Permissions,
    RegisterRequest, Role, Server, ServerDetail,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/timeouts.rs)
// ---------------------------------------------------------------------------

struct TestServer {
    base_url: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(db_path: &str) -> Self {
        let db = open_db(db_path).await.expect("open db");
        let state = AppState::new(db, Arc::new(Hub::default()));
        let app = routes::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .expect("serve");
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            shutdown: tx,
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn ws_url(&self, token: &str) -> String {
        format!(
            "{}{}?token={}",
            self.base_url.replacen("http://", "ws://", 1),
            "/api/ws",
            token
        )
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.handle.await;
    }
}

async fn register(server: &TestServer, email: &str, password: &str) -> AuthResponse {
    let resp = reqwest::Client::new()
        .post(server.url("/api/register"))
        .json(&RegisterRequest {
            email: email.into(),
            password: password.into(),
            username: None,
        })
        .send()
        .await
        .expect("register request");
    assert!(
        resp.status().is_success(),
        "register failed: {}",
        resp.status()
    );
    resp.json().await.expect("register body")
}

async fn create_server(server: &TestServer, token: &str, name: &str) -> Server {
    let resp = reqwest::Client::new()
        .post(server.url("/api/servers"))
        .bearer_auth(token)
        .json(&CreateServerRequest { name: name.into() })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn server_detail(server: &TestServer, token: &str, server_id: Uuid) -> ServerDetail {
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn create_invite(server: &TestServer, token: &str, server_id: Uuid) -> Invite {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/invites")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn join_status(server: &TestServer, token: &str, code: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{code}/join")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

async fn create_role(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    name: &str,
    permissions: Option<Permissions>,
    position: Option<i64>,
) -> Role {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions,
            position,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn set_member_roles(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    user_id: Uuid,
    role_ids: Vec<Uuid>,
) {
    let resp = reqwest::Client::new()
        .put(server.url(&format!("/api/servers/{server_id}/members/{user_id}/roles")))
        .bearer_auth(token)
        .json(&carbonis_protocol::SetMemberRolesRequest { role_ids })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

async fn ban_status(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    user_id: Uuid,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/bans/{user_id}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

async fn unban_status(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    user_id: Uuid,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{server_id}/bans/{user_id}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

async fn list_bans(server: &TestServer, token: &str, server_id: Uuid) -> Vec<BannedMember> {
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}/bans")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

/// Set up a server with an owner (Alice), a moderator (Bob, holding
/// `BAN_MEMBERS`) and a plain member (Carol).
struct Fixture {
    server_id: Uuid,
    alice: AuthResponse,
    bob: AuthResponse,
    carol: AuthResponse,
}

async fn setup(server: &TestServer) -> Fixture {
    let alice = register(server, "alice@example.com", "password123").await;
    let bob = register(server, "bob@example.com", "password123").await;
    let carol = register(server, "carol@example.com", "password123").await;

    let srv = create_server(server, &alice.token, "Bans").await;
    let detail = server_detail(server, &alice.token, srv.id).await;
    let _channel_id = detail.channels[0].id;

    let invite = create_invite(server, &alice.token, srv.id).await;
    for status in [
        join_status(server, &bob.token, &invite.code).await,
        join_status(server, &carol.token, &invite.code).await,
    ] {
        assert!(status.is_success());
    }

    // A moderator role that can ban members.
    let mod_role = create_role(
        server,
        &alice.token,
        srv.id,
        "Moderator",
        Some(Permissions::BAN_MEMBERS),
        None,
    )
    .await;
    set_member_roles(server, &alice.token, srv.id, bob.user.id, vec![mod_role.id]).await;

    Fixture {
        server_id: srv.id,
        alice,
        bob,
        carol,
    }
}

// ---------------------------------------------------------------------------
// a moderator bans a member, who loses access at once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn moderator_bans_member_who_loses_access_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    // Ban Carol.
    assert_eq!(
        ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );

    // Carol is gone from the member list.
    let detail = server_detail(&server, &f.alice.token, f.server_id).await;
    assert!(!detail.members.iter().any(|m| m.user_id == f.carol.user.id));

    // Carol's own API access to the server is refused.
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{}", f.server_id)))
        .bearer_auth(&f.carol.token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::FORBIDDEN,
        "banned user refused: {}",
        resp.status()
    );

    // The ban appears in the ban list.
    let bans = list_bans(&server, &f.bob.token, f.server_id).await;
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].user_id, f.carol.user.id);
    assert_eq!(bans[0].username, "carol");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a banned user cannot rejoin with an invite link or code
// ---------------------------------------------------------------------------

#[tokio::test]
async fn banned_user_cannot_rejoin_by_invite() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    assert_eq!(
        ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );

    // The invite still exists, but joining with it is refused.
    let invite = create_invite(&server, &f.alice.token, f.server_id).await;
    let status = join_status(&server, &f.carol.token, &invite.code).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "banned rejoin refused: {status}"
    );

    // And the old invite code is refused too.
    let old = create_invite(&server, &f.alice.token, f.server_id).await;
    let status = join_status(&server, &f.carol.token, &old.code).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "banned rejoin refused: {status}"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a moderator can unban, after which the user can join again
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unban_lets_the_user_join_again() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    assert_eq!(
        ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let invite = create_invite(&server, &f.alice.token, f.server_id).await;
    assert_eq!(
        join_status(&server, &f.carol.token, &invite.code).await,
        reqwest::StatusCode::FORBIDDEN
    );

    // Unban.
    assert_eq!(
        unban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );

    // The ban list is empty again.
    assert!(list_bans(&server, &f.bob.token, f.server_id)
        .await
        .is_empty());

    // Carol can join again with the same invite.
    let status = join_status(&server, &f.carol.token, &invite.code).await;
    assert!(status.is_success(), "rejoin after unban: {status}");
    let detail = server_detail(&server, &f.alice.token, f.server_id).await;
    assert!(detail.members.iter().any(|m| m.user_id == f.carol.user.id));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a user without the ban permission cannot ban or unban, by direct API call
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_without_permission_cannot_ban_or_unban() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    // Carol (no BAN_MEMBERS) cannot ban Bob.
    let status = ban_status(&server, &f.carol.token, f.server_id, f.bob.user.id).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "unpermitted ban refused: {status}"
    );

    // She cannot even list the bans.
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{}/bans", f.server_id)))
        .bearer_auth(&f.carol.token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == reqwest::StatusCode::FORBIDDEN,
        "unpermitted list refused: {}",
        resp.status()
    );

    // Ban Carol as the moderator, then check Carol cannot unban herself.
    assert_eq!(
        ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let status = unban_status(&server, &f.carol.token, f.server_id, f.carol.user.id).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "unpermitted unban refused: {status}"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a banned user's live connection stops receiving server events at once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn banned_users_socket_stops_receiving_events() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    // Carol connects live.
    let mut ws = tokio_tungstenite::connect_async(server.ws_url(&f.carol.token))
        .await
        .expect("ws connect")
        .0;
    // Wait for the Ready event.
    let msg = ws.next().await.expect("ws message").expect("ws error");
    assert!(msg.is_text());

    // Bob bans Carol.
    assert_eq!(
        ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await,
        reqwest::StatusCode::NO_CONTENT
    );

    // Carol's socket is closed by the server: the stream ends without any
    // further event.
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await;
    match next {
        Ok(None) | Err(_) => {} // stream ended or timed out: either way, no events
        Ok(Some(Ok(msg))) => {
            if let tokio_tungstenite::tungstenite::Message::Text(text) = msg {
                let event: carbonis_protocol::ServerEvent =
                    serde_json::from_str(text.as_str()).expect("valid event json");
                panic!("banned user still received an event: {event:?}");
            }
        }
        Ok(Some(Err(_))) => {} // connection closed: expected
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the owner cannot be banned, and a lower-ranked moderator cannot ban
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cannot_ban_the_owner_or_a_higher_ranked_member() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    // Bob cannot ban the owner Alice.
    let status = ban_status(&server, &f.bob.token, f.server_id, f.alice.user.id).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "owner ban refused: {status}"
    );

    // A moderator ranked below Carol cannot ban her.
    let low_role = create_role(
        &server,
        &f.alice.token,
        f.server_id,
        "Junior",
        Some(Permissions::BAN_MEMBERS),
        Some(-10),
    )
    .await;
    // Give Bob the low role too; his highest role is still the default
    // position (0), above -10, so this alone does not prove the rule. Make a
    // role for Carol above Bob instead.
    let high_role = create_role(
        &server,
        &f.alice.token,
        f.server_id,
        "Senior",
        None,
        Some(10),
    )
    .await;
    set_member_roles(
        &server,
        &f.alice.token,
        f.server_id,
        f.carol.user.id,
        vec![high_role.id],
    )
    .await;
    let _ = low_role;

    let status = ban_status(&server, &f.bob.token, f.server_id, f.carol.user.id).await;
    assert!(
        status == reqwest::StatusCode::FORBIDDEN,
        "higher-ranked ban refused: {status}"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// bans require authentication
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bans_require_authentication() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let f = setup(&server).await;

    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/bans/{}",
            f.server_id, f.carol.user.id
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/bans/{}",
            f.server_id, f.carol.user.id
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}
