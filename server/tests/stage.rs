//! End-to-end tests for stage channels (ticket #11): a stage shows separate
//! speaker and audience lists, audience members get listen-only tokens (the
//! media server, not just the UI, stops them publishing), raising a hand and
//! being invited lets them speak, moving them back mutes them, and only
//! members with the Manage Stage permission may manage the stage (NFR-2).

use std::sync::Arc;

use base64::Engine;
use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateRoleRequest,
    CreateServerRequest, Invite, Permissions, RegisterRequest, Role, Server, ServerDetail,
    SetMemberRolesRequest, StageSpeakerRequest, StageStartRequest, StageState, VoiceTokenResponse,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/voice.rs)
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

async fn create_channel(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    name: &str,
    kind: ChannelKind,
) -> Channel {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/channels")))
        .bearer_auth(token)
        .json(&CreateChannelRequest {
            name: name.into(),
            kind: Some(kind),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

fn stage_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!("/api/servers/{}/channels/{}/stage", server_id, channel_id)
}

fn voice_token_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/voice-token",
        server_id, channel_id
    )
}

async fn get_stage(server: &TestServer, token: &str, path: &str) -> StageState {
    let resp = reqwest::Client::new()
        .get(server.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json().await.unwrap()
}

async fn set_hand(
    server: &TestServer,
    token: &str,
    path: &str,
    raised: bool,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .put(server.url(&format!("{path}/hand")))
        .bearer_auth(token)
        .json(&serde_json::json!({ "raised": raised }))
        .send()
        .await
        .unwrap()
        .status()
}

async fn set_speaker(
    server: &TestServer,
    token: &str,
    path: &str,
    user_id: Uuid,
    speak: bool,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .put(server.url(&format!("{path}/speakers")))
        .bearer_auth(token)
        .json(&StageSpeakerRequest { user_id, speak })
        .send()
        .await
        .unwrap()
        .status()
}

async fn start_stage(
    server: &TestServer,
    token: &str,
    path: &str,
    topic: &str,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&format!("{path}/start")))
        .bearer_auth(token)
        .json(&StageStartRequest {
            topic: topic.into(),
        })
        .send()
        .await
        .unwrap()
        .status()
}

async fn end_stage(server: &TestServer, token: &str, path: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&format!("{path}/end")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
}

/// Decode the claims (second segment) of a JWT.
fn jwt_claims(token: &str) -> serde_json::Value {
    let payload = token
        .split('.')
        .nth(1)
        .expect("a JWT has a payload segment");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .expect("payload is base64url");
    serde_json::from_slice(&bytes).expect("payload is JSON")
}

/// Request a voice token and return the `canPublish` claim.
async fn can_publish(server: &TestServer, token: &str, server_id: Uuid, channel_id: Uuid) -> bool {
    let resp = reqwest::Client::new()
        .post(server.url(&voice_token_path(server_id, channel_id)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    jwt_claims(&body.token)["video"]["canPublish"]
        .as_bool()
        .unwrap()
}

// ---------------------------------------------------------------------------
// a stage channel can be created and shows separate speaker/audience state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stage_channel_creation_and_state() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Stage").await;
    let stage = create_channel(&server, &alice.token, srv.id, "talk", ChannelKind::Stage).await;
    assert_eq!(stage.kind, ChannelKind::Stage);

    // The kind round-trips through the DB.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let read_back = detail.channels.iter().find(|c| c.id == stage.id).unwrap();
    assert_eq!(read_back.kind, ChannelKind::Stage);

    // A fresh stage has no speakers, no hands and no topic.
    let state = get_stage(&server, &alice.token, &stage_path(srv.id, stage.id)).await;
    assert!(state.speakers.is_empty());
    assert!(state.raised_hands.is_empty());
    assert!(!state.started);
    assert_eq!(state.topic, None);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// audience members get listen-only tokens; speakers publish (FR-10, NFR-4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn audience_cannot_publish_speakers_can() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Stage").await;
    let stage = create_channel(&server, &alice.token, srv.id, "talk", ChannelKind::Stage).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    // Both are audience members: neither may publish, even though @everyone
    // holds Speak. The media server enforces this, not just the UI.
    assert!(!can_publish(&server, &alice.token, srv.id, stage.id).await);
    assert!(!can_publish(&server, &bob.token, srv.id, stage.id).await);

    // The owner invites Bob on stage.
    assert_eq!(
        set_speaker(
            &server,
            &alice.token,
            &stage_path(srv.id, stage.id),
            bob.user.id,
            true
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );

    // Bob may now publish; Alice (still audience) may not.
    assert!(can_publish(&server, &bob.token, srv.id, stage.id).await);
    assert!(!can_publish(&server, &alice.token, srv.id, stage.id).await);

    // Moving Bob back to the audience mutes him for everyone: his next token
    // is listen-only again.
    assert_eq!(
        set_speaker(
            &server,
            &alice.token,
            &stage_path(srv.id, stage.id),
            bob.user.id,
            false
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert!(!can_publish(&server, &bob.token, srv.id, stage.id).await);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// raising a hand and being invited (FR-10)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn raise_hand_and_invite() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Stage").await;
    let stage = create_channel(&server, &alice.token, srv.id, "talk", ChannelKind::Stage).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = stage_path(srv.id, stage.id);

    // Bob raises his hand.
    assert_eq!(
        set_hand(&server, &bob.token, &path, true).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let state = get_stage(&server, &alice.token, &path).await;
    assert_eq!(state.raised_hands, vec![bob.user.id]);
    assert!(state.speakers.is_empty());

    // The owner invites him: he becomes a speaker and his hand is lowered.
    assert_eq!(
        set_speaker(&server, &alice.token, &path, bob.user.id, true).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let state = get_stage(&server, &alice.token, &path).await;
    assert_eq!(state.speakers, vec![bob.user.id]);
    assert!(state.raised_hands.is_empty());

    // Bob lowers his own hand (no-op while a speaker) and stays a speaker.
    assert_eq!(
        set_hand(&server, &bob.token, &path, false).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let state = get_stage(&server, &alice.token, &path).await;
    assert_eq!(state.speakers, vec![bob.user.id]);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: only permitted users may manage the stage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_permitted_users_manage_stage() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Stage").await;
    let stage = create_channel(&server, &alice.token, srv.id, "talk", ChannelKind::Stage).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = stage_path(srv.id, stage.id);

    // Bob is a plain member without Manage Stage: every management action is
    // refused, even by direct request (NFR-2).
    assert_eq!(
        set_speaker(&server, &bob.token, &path, bob.user.id, true).await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        start_stage(&server, &bob.token, &path, "My talk").await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        end_stage(&server, &bob.token, &path).await,
        reqwest::StatusCode::FORBIDDEN
    );

    // Mallory is not a member: refused.
    assert_eq!(
        set_speaker(&server, &mallory.token, &path, bob.user.id, true).await,
        reqwest::StatusCode::FORBIDDEN
    );

    // Unauthenticated: refused.
    let resp = reqwest::Client::new()
        .get(server.url(&path))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // The owner grants Manage Stage to a new role and gives it to Bob.
    let role_resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateRoleRequest {
            name: "Moderator".into(),
            permissions: Some(Permissions::MANAGE_STAGE),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(role_resp.status().is_success());
    let role: Role = role_resp.json().await.unwrap();

    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&SetMemberRolesRequest {
            role_ids: vec![role.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob can now manage the stage: invite a speaker and start the stage.
    assert_eq!(
        set_speaker(&server, &bob.token, &path, bob.user.id, true).await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert_eq!(
        start_stage(&server, &bob.token, &path, "Weekly sync").await,
        reqwest::StatusCode::NO_CONTENT
    );
    let state = get_stage(&server, &alice.token, &path).await;
    assert!(state.started);
    assert_eq!(state.topic.as_deref(), Some("Weekly sync"));

    // Ending works too.
    assert_eq!(
        end_stage(&server, &bob.token, &path).await,
        reqwest::StatusCode::NO_CONTENT
    );
    let state = get_stage(&server, &alice.token, &path).await;
    assert!(!state.started);
    assert_eq!(state.topic, None);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// migration: clean install and upgrade from the previous schema
// ---------------------------------------------------------------------------

/// A clean install runs every migration, including the stage tables.
#[tokio::test]
async fn clean_install_creates_stage_tables() {
    let tmp = tempfile::tempdir().unwrap();
    let db = carbonis_server::state::open_db(tmp.path().join("carbonis.db").to_str().unwrap())
        .await
        .unwrap();

    let count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
         AND name IN ('stage_channels','stage_speakers','stage_hands')",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(count.0, 3);
}

/// Upgrading a database that already sits at version 0024 applies only the
/// new 0025 migration and leaves the existing schema untouched. This is the
/// path an operator takes when they pull a new build.
#[tokio::test]
async fn upgrade_from_0024_applies_stage_migration() {
    let tmp = tempfile::tempdir().unwrap();
    let db_url = format!(
        "sqlite:{}?mode=rwc",
        tmp.path().join("carbonis.db").display()
    );
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&db_url)
        .await
        .unwrap();

    // Create the tracking table exactly as sqlx does.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Apply 0001..=0024 by hand and record them, as an older build would have.
    let migrator = sqlx::migrate::Migrator::new(std::path::Path::new("./migrations"))
        .await
        .unwrap();
    for m in migrator.iter() {
        if m.version > 20250101000024 {
            continue;
        }
        sqlx::raw_sql(&m.sql).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (?, ?, true, ?, 0)",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(&pool)
        .await
        .unwrap();
    }

    // Running the full migrator now applies only 0025.
    migrator.run(&pool).await.unwrap();

    // The stage tables exist.
    let count: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
         AND name IN ('stage_channels','stage_speakers','stage_hands')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count.0, 3);

    // 0025 is recorded, and the pre-existing tables are still there.
    let v: (i64,) =
        sqlx::query_as("SELECT version FROM _sqlx_migrations WHERE version = 20250101000025")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(v.0, 20250101000025);
    let channels: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='channels'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(channels.0, 1);
}

#[tokio::test]
async fn stage_endpoints_refuse_text_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Stage").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let text = detail.channels[0].id; // #general

    let resp = reqwest::Client::new()
        .get(server.url(&stage_path(srv.id, text)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    server.stop().await;
}
