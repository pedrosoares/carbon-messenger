//! End-to-end tests for drop-in voice channels (ticket #8): voice channels
//! can be created, members get a media access token to join, and the server
//! refuses tokens to callers without permission — including by requesting a
//! token directly (NFR-2).

use std::sync::Arc;

use base64::Engine;
use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateServerRequest, Invite,
    MemberTimeout, Permissions, RegisterRequest, Server, ServerDetail, TimeoutMemberRequest,
    VoiceTokenResponse,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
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

fn voice_token_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/voice-token",
        server_id, channel_id
    )
}

async fn request_voice_token(server: &TestServer, token: &str, path: &str) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(server.url(path))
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

// ---------------------------------------------------------------------------
// a voice channel can be created, and members get a token to join
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_channel_creation_and_token_issued() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Voice").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    assert_eq!(voice.kind, ChannelKind::Voice);

    // The channel survives a read-back: the kind round-trips through the DB.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let read_back = detail.channels.iter().find(|c| c.id == voice.id).unwrap();
    assert_eq!(read_back.kind, ChannelKind::Voice);

    // Bob joins; both members can request a token.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;

    let path = voice_token_path(srv.id, voice.id);
    for (user, name) in [(&alice, "alice"), (&bob, "bob")] {
        let resp = reqwest::Client::new()
            .post(server.url(&path))
            .bearer_auth(user.token.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: VoiceTokenResponse = resp.json().await.unwrap();
        // The URL comes from configuration; the token is a signed JWT.
        assert!(!body.url.is_empty());
        assert_eq!(body.token.split('.').count(), 3);

        let claims = jwt_claims(&body.token);
        assert_eq!(
            claims["sub"].as_str(),
            Some(user.user.id.to_string().as_str())
        );
        assert_eq!(claims["name"].as_str(), Some(name));
        assert_eq!(
            claims["video"]["room"].as_str(),
            Some(voice.id.to_string().as_str())
        );
        assert_eq!(claims["video"]["roomJoin"].as_bool(), Some(true));
        // A member with the default permissions may speak.
        assert_eq!(claims["video"]["canPublish"].as_bool(), Some(true));
        assert_eq!(claims["video"]["canSubscribe"].as_bool(), Some(true));
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// streaming (ticket #29): only members with the Stream permission get a
// screen-share grant; everyone else gets a token that cannot publish one
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stream_grant_follows_stream_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Games").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = voice_token_path(srv.id, voice.id);

    // The owner holds every permission, so may stream.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(alice.token.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(body.can_stream);
    let sources = jwt_claims(&body.token)["video"]["canPublishSources"].clone();
    assert!(sources
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s == "screen_share"));

    // A default member lacks Stream: refused the screen-share grant, while
    // still getting the ordinary speaker token.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(bob.token.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(!body.can_stream);
    let claims = jwt_claims(&body.token);
    let sources = claims["video"]["canPublishSources"].as_array().unwrap();
    assert!(sources
        .iter()
        .all(|s| s != "screen_share" && s != "screen_share_audio"));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: non-members and unauthenticated callers are refused a token
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_token_requires_membership_and_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Voice").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let path = voice_token_path(srv.id, voice.id);

    // Mallory is not a member: refused.
    assert_eq!(
        request_voice_token(&server, &mallory.token, &path).await,
        reqwest::StatusCode::FORBIDDEN
    );

    // Unauthenticated: refused.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: a member without Connect cannot join, even by requesting a token
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_token_refused_without_connect_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Voice").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = voice_token_path(srv.id, voice.id);

    // Bob can join while @everyone holds Connect.
    assert_eq!(
        request_voice_token(&server, &bob.token, &path).await,
        reqwest::StatusCode::OK
    );

    // The owner strips Connect (and Speak) from @everyone.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();
    let resp = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, everyone.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(
                Permissions::VIEW_SERVER | Permissions::VIEW_CHANNEL | Permissions::POST_MESSAGE,
            ),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Now Bob is refused, even though he asks for a token directly.
    assert_eq!(
        request_voice_token(&server, &bob.token, &path).await,
        reqwest::StatusCode::FORBIDDEN
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a token is only issued for voice channels
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_token_refused_for_text_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Voice").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let text = detail.channels[0].id; // #general

    let resp = reqwest::Client::new()
        .post(server.url(&voice_token_path(srv.id, text)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// screen sharing (ticket #28): only members with Stream get the share source
// ---------------------------------------------------------------------------

/// Sets the `@everyone` role's permissions, the default for every member.
async fn set_everyone_permissions(
    server: &TestServer,
    owner_token: &str,
    server_id: Uuid,
    permissions: Permissions,
) {
    let detail = server_detail(server, owner_token, server_id).await;
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();
    let resp = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/roles/{}", server_id, everyone.id)))
        .bearer_auth(owner_token)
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

#[tokio::test]
async fn screen_share_source_needs_stream_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Stream").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = voice_token_path(srv.id, voice.id);

    // The default member role has no Stream: Bob may join and speak, but his
    // token does not carry the screen share source, and the response says so.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(!body.can_stream);
    let claims = jwt_claims(&body.token);
    let sources = claims["video"]["canPublishSources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s == "microphone"));
    assert!(!sources.iter().any(|s| s == "screen_share"));

    // The owner holds every permission, so the share source is granted.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(body.can_stream);
    let claims = jwt_claims(&body.token);
    let sources = claims["video"]["canPublishSources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s == "screen_share"));

    // Granting Stream to everyone lets Bob share; taking it back refuses him.
    set_everyone_permissions(
        &server,
        &alice.token,
        srv.id,
        Permissions::DEFAULT | Permissions::STREAM,
    )
    .await;
    let body: VoiceTokenResponse = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(body.can_stream);

    set_everyone_permissions(&server, &alice.token, srv.id, Permissions::DEFAULT).await;
    let body: VoiceTokenResponse = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!body.can_stream);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a timed-out member cannot join voice (ticket #7 rule)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timed_out_member_cannot_get_voice_token() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Voice").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = voice_token_path(srv.id, voice.id);

    // The owner times Bob out.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    let timeout: MemberTimeout = resp.json().await.unwrap();
    assert_eq!(timeout.user_id, bob.user.id);

    // Bob cannot get a voice token while timed out.
    assert_eq!(
        request_voice_token(&server, &bob.token, &path).await,
        reqwest::StatusCode::FORBIDDEN
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// webcam video permission (ticket #9): the token only allows camera sources
// when the member holds Video
// ---------------------------------------------------------------------------

#[tokio::test]
async fn voice_token_video_permission_controls_camera_source() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let srv = create_server(&server, &alice.token, "Voice").await;
    let voice = create_channel(&server, &alice.token, srv.id, "Lounge", ChannelKind::Voice).await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let path = voice_token_path(srv.id, voice.id);

    // With the default @everyone permissions (which include Video), Bob may
    // publish microphone and camera.
    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(body.can_publish);
    assert!(body.can_publish_video);
    let claims = jwt_claims(&body.token);
    assert_eq!(
        claims["video"]["canPublishSources"],
        serde_json::json!(["microphone", "camera"])
    );

    // The owner strips Video from @everyone. Bob keeps Speak, so he can still
    // join and talk, but the token no longer allows a camera source: the
    // media server refuses any video he tries to publish (NFR-2).
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();
    let resp = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, everyone.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(
                Permissions::VIEW_SERVER
                    | Permissions::VIEW_CHANNEL
                    | Permissions::POST_MESSAGE
                    | Permissions::CONNECT
                    | Permissions::SPEAK,
            ),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let resp = reqwest::Client::new()
        .post(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: VoiceTokenResponse = resp.json().await.unwrap();
    assert!(body.can_publish);
    assert!(!body.can_publish_video);
    let claims = jwt_claims(&body.token);
    assert_eq!(
        claims["video"]["canPublishSources"],
        serde_json::json!(["microphone"])
    );

    server.stop().await;
}
