//! End-to-end tests for the Cloudflare Realtime voice backend (ticket #10).
//!
//! A mock of Cloudflare's Realtime and TURN HTTP APIs stands in for the real
//! service, so the tests need no account. They check that:
//! - two members can join, publish and attach each other's microphone through
//!   the server's SDP relay;
//! - members without Connect or Speak, and callers who have not joined, are
//!   refused at the API (NFR-2);
//! - the Cloudflare app secret and TURN API token never appear in any response;
//! - refused credentials and missing configuration give a clear error.

use std::sync::{Arc, Mutex};

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode as AxumStatus},
    routing::{post, put},
    Json, Router,
};
use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CloudflarePublisher, CreateChannelRequest,
    CreateServerRequest, Invite, Permissions, RegisterRequest, Server, ServerDetail,
    VoiceTokenResponse,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub, DEFAULT_COMMAND_TIMEOUT, DEFAULT_MAX_UPLOAD_BYTES},
    voice::{LiveKitProvider, VoiceBackendKind},
    voice_cloudflare::{CloudflareConfig, CloudflareRealtime, CloudflareVoice},
};
use serde_json::{json, Value};
use uuid::Uuid;

const APP_SECRET: &str = "SUPERSECRET-APP-VALUE";
const TURN_TOKEN: &str = "SUPERSECRET-TURN-VALUE";

// ---------------------------------------------------------------------------
// mock Cloudflare Realtime + TURN API
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Mock {
    sessions: Mutex<u32>,
    /// (method path, JSON body) of every call, for assertions.
    calls: Mutex<Vec<(String, Value)>>,
}

type MockState = (Arc<Mock>, String, String); // (mock, expected app secret, expected turn token)

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == format!("Bearer {token}"))
        .unwrap_or(false)
}

fn refused() -> (AxumStatus, Json<Value>) {
    (
        AxumStatus::UNAUTHORIZED,
        Json(json!({ "success": false, "errors": [{ "code": 10000 }] })),
    )
}

async fn mock_new_session(
    State((mock, app_secret, _)): State<MockState>,
    Path(_app): Path<String>,
    headers: HeaderMap,
) -> (AxumStatus, Json<Value>) {
    if !authorized(&headers, &app_secret) {
        return refused();
    }
    let mut n = mock.sessions.lock().unwrap();
    *n += 1;
    mock.calls
        .lock()
        .unwrap()
        .push(("sessions/new".into(), Value::Null));
    (
        AxumStatus::OK,
        Json(json!({ "sessionId": format!("sess-{}", *n) })),
    )
}

async fn mock_tracks_new(
    State((mock, app_secret, _)): State<MockState>,
    Path((_app, session)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (AxumStatus, Json<Value>) {
    if !authorized(&headers, &app_secret) {
        return refused();
    }
    mock.calls
        .lock()
        .unwrap()
        .push((format!("tracks/new {session}"), body.clone()));
    let tracks: Vec<Value> = body["tracks"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|t| json!({ "mid": t["mid"], "trackName": t["trackName"] }))
        .collect();
    (
        AxumStatus::OK,
        Json(json!({
            "sessionDescription": { "type": "answer", "sdp": "v=0\r\na=mid:0\r\n" },
            "tracks": tracks,
        })),
    )
}

async fn mock_close_track(
    State((mock, app_secret, _)): State<MockState>,
    Path((_app, session)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (AxumStatus, Json<Value>) {
    if !authorized(&headers, &app_secret) {
        return refused();
    }
    mock.calls
        .lock()
        .unwrap()
        .push((format!("tracks/close {session}"), body));
    (AxumStatus::OK, Json(json!({})))
}

async fn mock_turn(
    State((mock, _, turn_token)): State<MockState>,
    Path(_key): Path<String>,
    headers: HeaderMap,
) -> (AxumStatus, Json<Value>) {
    if !authorized(&headers, &turn_token) {
        return refused();
    }
    mock.calls
        .lock()
        .unwrap()
        .push(("turn/credentials".into(), Value::Null));
    (
        AxumStatus::OK,
        Json(json!({
            "iceServers": {
                "urls": ["stun:stun.example.test:3478", "turn:turn.example.test:3478?transport=udp"],
                "username": "turn-user",
                "credential": "turn-credential",
            }
        })),
    )
}

/// Start the mock Cloudflare API. Returns its base URL and the call log.
async fn start_mock() -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let state: MockState = (mock.clone(), APP_SECRET.into(), TURN_TOKEN.into());
    let app = Router::new()
        .route("/v1/apps/{app}/sessions/new", post(mock_new_session))
        .route(
            "/v1/apps/{app}/sessions/{session}/tracks/new",
            post(mock_tracks_new),
        )
        .route(
            "/v1/apps/{app}/sessions/{session}/tracks/close",
            put(mock_close_track),
        )
        .route("/v1/turn/keys/{key}/credentials/generate", post(mock_turn))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{port}"), mock)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

struct TestServer {
    base_url: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
    _storage: tempfile::TempDir,
}

/// A Carbonis server whose voice backend is Cloudflare, pointed at `api_url`
/// with the given app secret.
async fn start(db_path: &str, api_url: &str, app_secret: &str) -> TestServer {
    let db = open_db(db_path).await.expect("open db");
    let config = CloudflareConfig {
        api_url: api_url.into(),
        app_id: "app-1".into(),
        app_secret: app_secret.into(),
        turn_key_id: "turn-key-1".into(),
        turn_api_token: TURN_TOKEN.into(),
    };
    let storage = tempfile::tempdir().unwrap();
    let state = AppState {
        db,
        hub: Arc::new(Hub::default()),
        activities: Arc::default(),
        voice: Arc::new(LiveKitProvider::new(
            "ws://localhost:7880",
            "devkey",
            "secret",
        )),
        cloudflare: Some(Arc::new(CloudflareVoice::new(CloudflareRealtime::new(
            config,
        )))),
        storage_dir: storage.path().to_path_buf(),
        max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
        max_avatar_bytes: carbonis_server::state::DEFAULT_MAX_AVATAR_BYTES,
        interactions: Arc::default(),
        command_timeout: DEFAULT_COMMAND_TIMEOUT,
    };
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
    TestServer {
        base_url: format!("http://127.0.0.1:{port}"),
        shutdown: tx,
        handle,
        _storage: storage,
    }
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.handle.await;
    }
}

async fn register(server: &TestServer, email: &str) -> AuthResponse {
    let resp = reqwest::Client::new()
        .post(server.url("/api/register"))
        .json(&RegisterRequest {
            email: email.into(),
            password: "password123".into(),
            username: None,
        })
        .send()
        .await
        .expect("register request");
    assert!(resp.status().is_success());
    resp.json().await.expect("register body")
}

async fn create_server(server: &TestServer, token: &str) -> Server {
    let resp = reqwest::Client::new()
        .post(server.url("/api/servers"))
        .bearer_auth(token)
        .json(&CreateServerRequest {
            name: "Voice".into(),
        })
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

async fn create_voice_channel(server: &TestServer, token: &str, server_id: Uuid) -> Channel {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/channels")))
        .bearer_auth(token)
        .json(&CreateChannelRequest {
            name: "Lounge".into(),
            kind: Some(ChannelKind::Voice),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

fn cf_path(server_id: Uuid, channel_id: Uuid, rest: &str) -> String {
    format!("/api/servers/{server_id}/channels/{channel_id}/voice/cloudflare{rest}")
}

fn voice_token_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!("/api/servers/{server_id}/channels/{channel_id}/voice-token")
}

/// A minimal WebRTC audio offer whose media section is `mid`.
fn offer(mid: &str) -> String {
    format!(
        "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na=sendonly\r\n"
    )
}

async fn join_voice(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&voice_token_path(server_id, channel_id)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

async fn publish(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    sdp: &str,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&cf_path(server_id, channel_id, "/publish")))
        .bearer_auth(token)
        .json(&json!({ "sdp": sdp }))
        .send()
        .await
        .unwrap()
        .status()
}

/// Set the @everyone role's permissions (the owner's call).
async fn set_everyone(server: &TestServer, owner: &str, server_id: Uuid, permissions: Permissions) {
    let detail = server_detail(server, owner, server_id).await;
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();
    let resp = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{server_id}/roles/{}", everyone.id)))
        .bearer_auth(owner)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(permissions),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

// ---------------------------------------------------------------------------
// two members join, hear each other, and no secret reaches the client
// ---------------------------------------------------------------------------

#[tokio::test]
async fn two_members_publish_and_attach_each_other_without_secrets() {
    let (api_url, mock) = start_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let server = start(
        tmp.path().join("carbonis.db").to_str().unwrap(),
        &api_url,
        APP_SECRET,
    )
    .await;

    let alice = register(&server, "alice@example.com").await;
    let bob = register(&server, "bob@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    let channel = create_voice_channel(&server, &alice.token, srv.id).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    // Both join: the response names the Cloudflare backend and carries TURN
    // servers, and nothing secret.
    let mut all_bodies = String::new();
    for member in [&alice, &bob] {
        let resp = join_voice(&server, &member.token, srv.id, channel.id).await;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let text = resp.text().await.unwrap();
        all_bodies.push_str(&text);
        let body: VoiceTokenResponse = serde_json::from_str(&text).unwrap();
        assert_eq!(body.backend, "cloudflare");
        assert!(body.can_publish);
        assert_eq!(body.ice_servers.len(), 1);
        assert_eq!(body.ice_servers[0].username.as_deref(), Some("turn-user"));
    }

    // Alice publishes her microphone; Bob sees her and attaches her track.
    let alice_offer = offer("0");
    let resp = reqwest::Client::new()
        .post(server.url(&cf_path(srv.id, channel.id, "/publish")))
        .bearer_auth(&alice.token)
        .json(&json!({ "sdp": alice_offer }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let answer: Value = resp.json().await.unwrap();
    assert!(answer["sdp"].as_str().unwrap().starts_with("v=0"));

    let resp = reqwest::Client::new()
        .get(server.url(&cf_path(srv.id, channel.id, "/publishers")))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let publishers: Vec<CloudflarePublisher> = resp.json().await.unwrap();
    assert_eq!(publishers.len(), 1);
    assert_eq!(publishers[0].user_id, alice.user.id);
    assert_eq!(publishers[0].track_name, "microphone");
    let session_id = publishers[0].session_id.clone();

    let resp = reqwest::Client::new()
        .post(server.url(&cf_path(srv.id, channel.id, "/subscribe")))
        .bearer_auth(&bob.token)
        .json(&json!({
            "session_id": session_id,
            "track_name": "microphone",
            "sdp": offer("0"),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // Alice does not see her own microphone in the list.
    let resp = reqwest::Client::new()
        .get(server.url(&cf_path(srv.id, channel.id, "/publishers")))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    let own: Vec<CloudflarePublisher> = resp.json().await.unwrap();
    assert!(own.is_empty());

    // The Cloudflare calls were made by the server with its credentials.
    let (local, remote) = {
        let calls = mock.calls.lock().unwrap();
        let count = |location: &str| {
            calls
                .iter()
                .filter(|(_, body)| body["tracks"][0]["location"] == location)
                .count()
        };
        (count("local"), count("remote"))
    };
    assert_eq!(local, 1);
    assert_eq!(remote, 1);

    // Neither the app secret nor the TURN API token reached a client.
    assert!(!all_bodies.contains(APP_SECRET));
    assert!(!all_bodies.contains(TURN_TOKEN));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: callers without permission, or who have not joined, are refused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cloudflare_routes_refuse_non_members_and_unjoined_callers() {
    let (api_url, _mock) = start_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let server = start(
        tmp.path().join("carbonis.db").to_str().unwrap(),
        &api_url,
        APP_SECRET,
    )
    .await;

    let alice = register(&server, "alice@example.com").await;
    let bob = register(&server, "bob@example.com").await;
    let mallory = register(&server, "mallory@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    let channel = create_voice_channel(&server, &alice.token, srv.id).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    // Mallory is not a member: refused to join and to use any route.
    assert_eq!(
        join_voice(&server, &mallory.token, srv.id, channel.id)
            .await
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        publish(&server, &mallory.token, srv.id, channel.id, &offer("0")).await,
        reqwest::StatusCode::FORBIDDEN
    );
    let resp = reqwest::Client::new()
        .get(server.url(&cf_path(srv.id, channel.id, "/publishers")))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated: refused.
    let resp = reqwest::Client::new()
        .post(server.url(&cf_path(srv.id, channel.id, "/publish")))
        .json(&json!({ "sdp": offer("0") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Bob is a member but has not joined: publishing and listing are refused.
    assert_eq!(
        publish(&server, &bob.token, srv.id, channel.id, &offer("0")).await,
        reqwest::StatusCode::FORBIDDEN
    );
    let resp = reqwest::Client::new()
        .get(server.url(&cf_path(srv.id, channel.id, "/publishers")))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Alice joins and publishes; Bob, who has not joined, may not attach it.
    assert_eq!(
        join_voice(&server, &alice.token, srv.id, channel.id)
            .await
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        publish(&server, &alice.token, srv.id, channel.id, &offer("0")).await,
        reqwest::StatusCode::OK
    );
    let resp = reqwest::Client::new()
        .get(server.url(&cf_path(srv.id, channel.id, "/publishers")))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    let publishers: Vec<CloudflarePublisher> = resp.json().await.unwrap();
    assert!(
        publishers.is_empty(),
        "the caller never lists its own track"
    );
    let resp = reqwest::Client::new()
        .post(server.url(&cf_path(srv.id, channel.id, "/subscribe")))
        .bearer_auth(&bob.token)
        .json(&json!({ "session_id": "sess-1", "track_name": "mic", "sdp": offer("0") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob joins; asking for a track that is not published is refused.
    join_voice(&server, &bob.token, srv.id, channel.id).await;
    let resp = reqwest::Client::new()
        .post(server.url(&cf_path(srv.id, channel.id, "/subscribe")))
        .bearer_auth(&bob.token)
        .json(&json!({ "session_id": "sess-999", "track_name": "mic", "sdp": offer("0") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a listen-only member joins but cannot publish
// ---------------------------------------------------------------------------

#[tokio::test]
async fn listen_only_member_cannot_publish() {
    let (api_url, _mock) = start_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let server = start(
        tmp.path().join("carbonis.db").to_str().unwrap(),
        &api_url,
        APP_SECRET,
    )
    .await;

    let alice = register(&server, "alice@example.com").await;
    let bob = register(&server, "bob@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    let channel = create_voice_channel(&server, &alice.token, srv.id).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    // @everyone keeps Connect but loses Speak.
    set_everyone(
        &server,
        &alice.token,
        srv.id,
        Permissions::VIEW_SERVER
            | Permissions::VIEW_CHANNEL
            | Permissions::POST_MESSAGE
            | Permissions::CONNECT,
    )
    .await;

    let resp = join_voice(&server, &bob.token, srv.id, channel.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(!body.can_publish);

    // The join works but publishing is refused at the API.
    assert_eq!(
        publish(&server, &bob.token, srv.id, channel.id, &offer("0")).await,
        reqwest::StatusCode::FORBIDDEN
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// missing or wrong credentials give a clear error
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wrong_app_secret_is_reported_clearly() {
    let (api_url, _mock) = start_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let server = start(
        tmp.path().join("carbonis.db").to_str().unwrap(),
        &api_url,
        "not-the-secret",
    )
    .await;

    let alice = register(&server, "alice@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    let channel = create_voice_channel(&server, &alice.token, srv.id).await;

    let resp = join_voice(&server, &alice.token, srv.id, channel.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = resp.json().await.unwrap();
    let message = body["error"].as_str().unwrap();
    assert!(message.contains("rejected the credentials"), "{message}");
    assert!(
        message.contains("CLOUDFLARE_REALTIME_APP_SECRET"),
        "{message}"
    );
    assert!(!message.contains("not-the-secret"));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// webcam and screen shares need their permissions, also when called directly
// (tickets #9, #28, #29, #30)
// ---------------------------------------------------------------------------

/// Publish one track of the given source through the API.
async fn publish_source(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    source: &str,
) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(&cf_path(server_id, channel_id, "/publish")))
        .bearer_auth(token)
        .json(&json!({ "sdp": offer("0"), "source": source }))
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn video_and_share_need_their_permissions_at_the_api() {
    let (api_url, mock) = start_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let server = start(
        tmp.path().join("carbonis.db").to_str().unwrap(),
        &api_url,
        APP_SECRET,
    )
    .await;

    let alice = register(&server, "alice@example.com").await;
    let bob = register(&server, "bob@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    let channel = create_voice_channel(&server, &alice.token, srv.id).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    // @everyone may connect and speak, but not show video or stream.
    set_everyone(
        &server,
        &alice.token,
        srv.id,
        Permissions::VIEW_SERVER
            | Permissions::VIEW_CHANNEL
            | Permissions::POST_MESSAGE
            | Permissions::CONNECT
            | Permissions::SPEAK,
    )
    .await;

    let resp = join_voice(&server, &bob.token, srv.id, channel.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let token: VoiceTokenResponse = resp.json().await.unwrap();
    assert_eq!(token.backend, "cloudflare");
    assert!(token.can_publish);
    assert!(!token.can_publish_video);
    assert!(!token.can_stream);

    // Refused when called directly, whatever the client shows.
    for source in ["camera", "screen_share", "screen_share_audio"] {
        assert_eq!(
            publish_source(&server, &bob.token, srv.id, channel.id, source).await,
            reqwest::StatusCode::FORBIDDEN,
            "{source} must be refused without its permission"
        );
    }
    assert_eq!(
        publish_source(&server, &bob.token, srv.id, channel.id, "webcam").await,
        reqwest::StatusCode::BAD_REQUEST
    );
    // Nothing reached Cloudflare for the refused publishes.
    let track_calls = |mock: &Mock| {
        mock.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.starts_with("tracks/new"))
            .count()
    };
    assert_eq!(track_calls(&mock), 0);

    // The microphone is still allowed, on a track of its own name.
    assert_eq!(
        publish_source(&server, &bob.token, srv.id, channel.id, "microphone").await,
        reqwest::StatusCode::OK
    );
    assert_eq!(track_calls(&mock), 1);
    let mic_track = mock
        .calls
        .lock()
        .unwrap()
        .iter()
        .find(|(path, _)| path.starts_with("tracks/new"))
        .map(|(_, body)| body["tracks"][0]["trackName"].clone())
        .unwrap();
    assert_eq!(mic_track, "microphone");

    // Grant Video and Stream: the same member may now publish each source.
    set_everyone(
        &server,
        &alice.token,
        srv.id,
        Permissions::VIEW_SERVER
            | Permissions::VIEW_CHANNEL
            | Permissions::POST_MESSAGE
            | Permissions::CONNECT
            | Permissions::SPEAK
            | Permissions::VIDEO
            | Permissions::STREAM,
    )
    .await;
    let resp = join_voice(&server, &bob.token, srv.id, channel.id).await;
    let token: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(token.can_publish_video);
    assert!(token.can_stream);
    for source in ["camera", "screen_share", "screen_share_audio"] {
        assert_eq!(
            publish_source(&server, &bob.token, srv.id, channel.id, source).await,
            reqwest::StatusCode::OK,
            "{source} must be allowed with its permission"
        );
    }

    // Turning the camera off stops that track on Cloudflare.
    let resp = reqwest::Client::new()
        .delete(server.url(&cf_path(srv.id, channel.id, "/publish/camera")))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(mock
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(path, _)| path.starts_with("tracks/close")));

    server.stop().await;
}

#[test]
fn configuration_errors_name_what_is_missing() {
    for name in [
        "CLOUDFLARE_REALTIME_APP_ID",
        "CLOUDFLARE_REALTIME_APP_SECRET",
        "CLOUDFLARE_TURN_KEY_ID",
        "CLOUDFLARE_TURN_KEY_API_TOKEN",
        "CLOUDFLARE_REALTIME_API_URL",
    ] {
        std::env::remove_var(name);
    }
    let err = CloudflareConfig::from_env()
        .err()
        .expect("missing config is an error");
    assert!(err.contains("CLOUDFLARE_REALTIME_APP_ID"), "{err}");
    assert!(err.contains("CLOUDFLARE_TURN_KEY_API_TOKEN"), "{err}");

    std::env::set_var("CARBONIS_VOICE_BACKEND", "cloudfare");
    let err = VoiceBackendKind::from_env().expect_err("typo is an error");
    assert!(err.contains("cloudfare"), "{err}");
    std::env::set_var("CARBONIS_VOICE_BACKEND", "cloudflare");
    assert_eq!(
        VoiceBackendKind::from_env().unwrap(),
        VoiceBackendKind::Cloudflare
    );
    std::env::remove_var("CARBONIS_VOICE_BACKEND");
    assert_eq!(
        VoiceBackendKind::from_env().unwrap(),
        VoiceBackendKind::LiveKit
    );
}
