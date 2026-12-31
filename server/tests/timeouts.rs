//! End-to-end tests for member timeouts (ticket #7): a moderator times out a
//! member for a chosen duration, the member can read but cannot post while
//! timed out, the timeout can be removed early or simply expires, and only
//! permitted moderators who outrank the target may apply one.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateRoleRequest, CreateServerRequest, Invite, MemberTimeout, Permissions,
    RegisterRequest, Role, SendMessageRequest, Server, ServerDetail, ServerEvent,
    SetMemberRolesRequest, TimeoutMemberRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/api.rs)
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

    fn ws_url(&self, token: Option<&str>) -> String {
        let base = self.base_url.replacen("http://", "ws://", 1);
        match token {
            Some(t) => format!("{base}/api/ws?token={t}"),
            None => format!("{base}/api/ws"),
        }
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.handle.await;
    }
}

async fn register(server: &TestServer, email: &str, password: &str) -> AuthResponse {
    let client = reqwest::Client::new();
    let resp = client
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

async fn join(server: &TestServer, token: &str, code: &str) {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{code}/join")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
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
        .json(&SetMemberRolesRequest { role_ids })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

async fn next_event(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> ServerEvent {
    loop {
        let msg = ws.next().await.expect("ws message").expect("ws error");
        if let tokio_tungstenite::tungstenite::Message::Text(text) = msg {
            return serde_json::from_str(text.as_str()).expect("valid event json");
        }
    }
}

/// Set up a server with an owner (Alice), a moderator (Bob, holding
/// `TIMEOUT_MEMBERS`) and a plain member (Carol). Returns the ids needed by
/// the tests.
struct Fixture {
    server_id: Uuid,
    channel_id: Uuid,
    alice: AuthResponse,
    bob: AuthResponse,
    carol: AuthResponse,
}

async fn setup(server: &TestServer) -> Fixture {
    let alice = register(server, "alice@example.com", "password123").await;
    let bob = register(server, "bob@example.com", "password123").await;
    let carol = register(server, "carol@example.com", "password123").await;

    let srv = create_server(server, &alice.token, "Timeouts").await;
    let detail = server_detail(server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let invite = create_invite(server, &alice.token, srv.id).await;
    join(server, &bob.token, &invite.code).await;
    join(server, &carol.token, &invite.code).await;

    // A moderator role that can time members out.
    let mod_role = create_role(
        server,
        &alice.token,
        srv.id,
        "Moderator",
        Some(Permissions::TIMEOUT_MEMBERS),
        None,
    )
    .await;
    set_member_roles(server, &alice.token, srv.id, bob.user.id, vec![mod_role.id]).await;

    Fixture {
        server_id: srv.id,
        channel_id,
        alice,
        bob,
        carol,
    }
}

fn messages_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/messages",
        server_id, channel_id
    )
}

async fn post_message(
    server: &TestServer,
    token: &str,
    path: &str,
    content: &str,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(path))
        .bearer_auth(token)
        .json(&SendMessageRequest {
            content: content.into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .status()
}

// ---------------------------------------------------------------------------
// a moderator times out a member, who can read but not post
// ---------------------------------------------------------------------------

#[tokio::test]
async fn moderator_times_out_member_who_cannot_post() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Bob times out Carol for 60 seconds.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let timeout: MemberTimeout = resp.json().await.unwrap();
    assert_eq!(timeout.user_id, fx.carol.user.id);
    // The expiry is in the future, roughly 60 seconds from now.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(timeout.expires_at > now);
    assert!(timeout.expires_at <= now + 60 * 1000 + 5000);

    // Carol can still read the channel history.
    let resp = reqwest::Client::new()
        .get(server.url(&path))
        .bearer_auth(&fx.carol.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // Carol cannot post: refused with 403.
    let status = post_message(&server, &fx.carol.token, &path, "hello").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    // The member list shows Carol's timeout_until.
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    let carol_member = detail
        .members
        .iter()
        .find(|m| m.user_id == fx.carol.user.id)
        .expect("carol in member list");
    assert!(
        carol_member.timeout_until.is_some(),
        "timed-out member must show timeout_until"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the timed-out member is told until when, live
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timed_out_member_sees_until_when() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // Carol connects over the WebSocket.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&fx.carol.token)))
        .await
        .expect("carol ws");
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready));

    // Bob times out Carol; Carol receives the event with the expiry.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 120,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    let timeout: MemberTimeout = resp.json().await.unwrap();

    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("MemberTimedOut not delivered within 1s");
    match received {
        ServerEvent::MemberTimedOut {
            server_id,
            user_id,
            expires_at,
        } => {
            assert_eq!(server_id, fx.server_id);
            assert_eq!(user_id, fx.carol.user.id);
            assert_eq!(expires_at, timeout.expires_at);
        }
        other => panic!("expected MemberTimedOut, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a timed-out member cannot react, and can again once the timeout is removed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_blocks_reactions_and_removal_restores_posting() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Alice posts a message for Carol to react to.
    let message: carbonis_protocol::Message = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&fx.alice.token)
        .json(&SendMessageRequest {
            content: "react to me".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Bob times out Carol.
    reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 300,
            reason: None,
        })
        .send()
        .await
        .unwrap();

    // Carol cannot react: refused.
    let resp = reqwest::Client::new()
        .put(server.url(&format!("{}/{}/reactions/{}", path, message.id, "🎉")))
        .bearer_auth(&fx.carol.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob removes the timeout early.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // Carol can post again.
    let status = post_message(&server, &fx.carol.token, &path, "back").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    // And the member list no longer shows a timeout.
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    let carol_member = detail
        .members
        .iter()
        .find(|m| m.user_id == fx.carol.user.id)
        .unwrap();
    assert!(carol_member.timeout_until.is_none());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the timeout expires on its own and posting is restored
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_expires_and_restores_posting() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Bob times out Carol for one second.
    reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 1,
            reason: None,
        })
        .send()
        .await
        .unwrap();

    // While the timeout runs, Carol cannot post.
    let status = post_message(&server, &fx.carol.token, &path, "muted").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    // Wait for the timeout to expire.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    // Carol can post again.
    let status = post_message(&server, &fx.carol.token, &path, "free").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// permission checks: only permitted moderators who outrank the target
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_without_permission_cannot_time_out() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // Carol has no TIMEOUT_MEMBERS: she cannot time out Bob.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.bob.user.id
        )))
        .bearer_auth(&fx.carol.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

#[tokio::test]
async fn member_ranked_lower_cannot_time_out() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Hierarchy").await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    join(&server, &carol.token, &invite.code).await;

    // Bob gets a moderator role at a low position; Carol gets a role above it.
    let bob_role = create_role(
        &server,
        &alice.token,
        srv.id,
        "LowMod",
        Some(Permissions::TIMEOUT_MEMBERS),
        Some(1),
    )
    .await;
    let carol_role = create_role(&server, &alice.token, srv.id, "HighMember", None, Some(10)).await;
    set_member_roles(
        &server,
        &alice.token,
        srv.id,
        bob.user.id,
        vec![bob_role.id],
    )
    .await;
    set_member_roles(
        &server,
        &alice.token,
        srv.id,
        carol.user.id,
        vec![carol_role.id],
    )
    .await;

    // Bob (lower) tries to time out Carol (higher): refused.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            srv.id, carol.user.id
        )))
        .bearer_auth(&bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

#[tokio::test]
async fn cannot_time_out_the_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // Bob (moderator) tries to time out Alice (owner): refused.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.alice.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// invalid durations are rejected
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_duration_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // Zero seconds: bad request.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 0,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // More than 28 days: bad request.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .bearer_auth(&fx.bob.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 29 * 24 * 60 * 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// unauthenticated callers are refused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_requires_authentication() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // No token: 401.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            fx.server_id, fx.carol.user.id
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}
