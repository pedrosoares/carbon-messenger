//! End-to-end tests for server verification levels (ticket #31): a server
//! owner picks a verification level that new members must meet before posting;
//! a member who does not meet it is refused and told why, by direct API call;
//! the same member can post once the condition is met; and members who hold a
//! role are exempt.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateRoleRequest, CreateServerRequest, ErrorBody, Invite, Permissions,
    RegisterRequest, Role, SendMessageRequest, Server, ServerDetail, SetMemberRolesRequest,
    UpdateVerificationRequest, VerificationLevel,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/automod.rs)
// ---------------------------------------------------------------------------

struct TestServer {
    base_url: String,
    /// A clone of the server's pool so a test can backdate timestamps to make
    /// a verification condition met.
    db: sqlx::Pool<sqlx::Sqlite>,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(db_path: &str) -> Self {
        let db = open_db(db_path).await.expect("open db");
        let db_for_test = db.clone();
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
            db: db_for_test,
            shutdown: tx,
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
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
    assert!(resp.status().is_success(), "register failed");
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
) -> Role {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions,
            position: None,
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

fn messages_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/messages",
        server_id, channel_id
    )
}

fn verification_path(server_id: Uuid) -> String {
    format!("/api/servers/{server_id}/verification")
}

/// Set the server's verification level, returning the HTTP status.
async fn set_verification(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    body: UpdateVerificationRequest,
) -> reqwest::StatusCode {
    let resp = reqwest::Client::new()
        .put(server.url(&verification_path(server_id)))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    resp.status()
}

/// Post a message, returning the status and (when the body is JSON) the error
/// body, so a test can check the author was told why.
async fn post_message(
    server: &TestServer,
    token: &str,
    path: &str,
    content: &str,
) -> (reqwest::StatusCode, Option<ErrorBody>) {
    let resp = reqwest::Client::new()
        .post(server.url(path))
        .bearer_auth(token)
        .json(&SendMessageRequest {
            content: content.into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.json::<ErrorBody>().await.ok();
    (status, body)
}

async fn message_contents(server: &TestServer, token: &str, path: &str) -> Vec<String> {
    let resp = reqwest::Client::new()
        .get(server.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let page: carbonis_protocol::MessagesResponse = resp.json().await.unwrap();
    page.messages.into_iter().map(|m| m.content).collect()
}

/// Backdate a member's `joined_at` so the membership condition is met.
async fn backdate_member_joined(
    db: &sqlx::Pool<sqlx::Sqlite>,
    server_id: Uuid,
    user_id: Uuid,
    joined_at: i64,
) {
    sqlx::query("UPDATE server_members SET joined_at = ? WHERE server_id = ? AND user_id = ?")
        .bind(joined_at)
        .bind(server_id.to_string())
        .bind(user_id.to_string())
        .execute(db)
        .await
        .unwrap();
}

/// Backdate a user's account `created_at` so the account-age condition is met.
async fn backdate_user_created(db: &sqlx::Pool<sqlx::Sqlite>, user_id: Uuid, created_at: i64) {
    sqlx::query("UPDATE users SET created_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(user_id.to_string())
        .execute(db)
        .await
        .unwrap();
}

/// One day in milliseconds.
const DAY_MS: i64 = 86_400_000;

/// Set up a server with an owner (Alice) and a plain member (Carol) who holds
/// no roles.
struct Fixture {
    server_id: Uuid,
    channel_id: Uuid,
    alice: AuthResponse,
    carol: AuthResponse,
}

async fn setup(server: &TestServer) -> Fixture {
    let alice = register(server, "alice@example.com", "password123").await;
    let carol = register(server, "carol@example.com", "password123").await;

    let srv = create_server(server, &alice.token, "Verified").await;
    let detail = server_detail(server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let invite = create_invite(server, &alice.token, srv.id).await;
    join(server, &carol.token, &invite.code).await;

    Fixture {
        server_id: srv.id,
        channel_id,
        alice,
        carol,
    }
}

// ---------------------------------------------------------------------------
// the owner can choose a level in server settings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_can_set_verification_level() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    // A fresh server starts with no verification.
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    assert_eq!(detail.server.verification_level, VerificationLevel::None);

    // The owner picks the membership level.
    let status = set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::Membership,
            duration_secs: 86_400,
        },
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);

    // The choice is reflected in the server detail.
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    assert_eq!(
        detail.server.verification_level,
        VerificationLevel::Membership
    );
    assert_eq!(detail.server.verification_duration_secs, 86_400);

    // The owner can also pick the account-age level, and turn it back off.
    let status = set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::AccountAge,
            duration_secs: 3_600,
        },
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    assert_eq!(
        detail.server.verification_level,
        VerificationLevel::AccountAge
    );

    let status = set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::None,
            duration_secs: 0,
        },
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let detail = server_detail(&server, &fx.alice.token, fx.server_id).await;
    assert_eq!(detail.server.verification_level, VerificationLevel::None);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a member below the level cannot post and is told why
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_below_verification_cannot_post() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // The owner requires members to be here for at least a day. Carol just
    // joined, so she does not meet it.
    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::Membership,
            duration_secs: 86_400,
        },
    )
    .await;

    // Carol posts: refused with 403 and told why, by direct API call.
    let (status, body) = post_message(&server, &fx.carol.token, &path, "hello").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    let err = body.expect("error body").error;
    assert!(
        err.to_lowercase().contains("member"),
        "author must be told why, got: {err}"
    );

    // The blocked message is not stored.
    let contents = message_contents(&server, &fx.carol.token, &path).await;
    assert!(contents.is_empty(), "blocked message must not be stored");

    server.stop().await;
}

#[tokio::test]
async fn member_below_account_age_cannot_post() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // The owner requires accounts to be at least a day old. Carol's account is
    // brand new, so she does not meet it.
    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::AccountAge,
            duration_secs: 86_400,
        },
    )
    .await;

    let (status, body) = post_message(&server, &fx.carol.token, &path, "hello").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    let err = body.expect("error body").error;
    assert!(
        err.to_lowercase().contains("account"),
        "author must be told why, got: {err}"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the same member can post once the condition is met
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_can_post_once_membership_condition_met() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::Membership,
            duration_secs: 86_400,
        },
    )
    .await;

    // Blocked while Carol is a new member.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "blocked").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    // Make the condition met: Carol has been here for two days.
    let two_days_ago = carbonis_server::auth::now_ms() - 2 * DAY_MS;
    backdate_member_joined(&server.db, fx.server_id, fx.carol.user.id, two_days_ago).await;

    // The same member can now post.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "allowed").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let contents = message_contents(&server, &fx.carol.token, &path).await;
    assert!(contents.iter().any(|c| c == "allowed"));

    server.stop().await;
}

#[tokio::test]
async fn member_can_post_once_account_age_condition_met() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::AccountAge,
            duration_secs: 86_400,
        },
    )
    .await;

    // Blocked while Carol's account is new.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "blocked").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    // Make the condition met: Carol's account is two days old.
    let two_days_ago = carbonis_server::auth::now_ms() - 2 * DAY_MS;
    backdate_user_created(&server.db, fx.carol.user.id, two_days_ago).await;

    let (status, _) = post_message(&server, &fx.carol.token, &path, "allowed").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// members who have a role assigned are exempt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_with_role_is_exempt() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Give Carol a role.
    let role = create_role(&server, &fx.alice.token, fx.server_id, "Trusted", None).await;
    set_member_roles(
        &server,
        &fx.alice.token,
        fx.server_id,
        fx.carol.user.id,
        vec![role.id],
    )
    .await;

    // The owner requires members to be here for at least a day.
    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::Membership,
            duration_secs: 86_400,
        },
    )
    .await;

    // Carol holds a role, so she is exempt and can post even though she just
    // joined.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "exempt").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let contents = message_contents(&server, &fx.carol.token, &path).await;
    assert!(contents.iter().any(|c| c == "exempt"));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the owner is exempt, and only the owner (or MANAGE_SERVER) can set the level
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_is_exempt_and_only_owner_can_set_level() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    set_verification(
        &server,
        &fx.alice.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::Membership,
            duration_secs: 86_400,
        },
    )
    .await;

    // The owner is exempt and can post.
    let (status, _) = post_message(&server, &fx.alice.token, &path, "owner").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    // A member without MANAGE_SERVER cannot change the level.
    let status = set_verification(
        &server,
        &fx.carol.token,
        fx.server_id,
        UpdateVerificationRequest {
            level: VerificationLevel::None,
            duration_secs: 0,
        },
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}
