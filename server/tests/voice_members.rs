//! End-to-end tests for the list of people connected to each voice channel. A
//! mock of LiveKit's RoomService API stands in for the media server.

use std::sync::Arc;

use axum::{extract::Path, routing::post, Json, Router};
use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, ChannelOverride, CreateChannelRequest, CreateServerRequest,
    Invite, OverrideState, Permissions, RegisterRequest, Server, ServerDetail,
    SetChannelOverridesRequest, VoiceChannelMembers,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
    voice::LiveKitProvider,
};
use serde_json::{json, Value};
use uuid::Uuid;

struct TestServer {
    base_url: String,
    _dir: tempfile::TempDir,
}

impl TestServer {
    /// Start a server whose media server is at `media_url`.
    async fn start(media_url: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(dir.path().join("carbonis.db").to_str().unwrap())
            .await
            .expect("open db");
        let mut state = AppState::new(db, Arc::new(Hub::default()));
        state.voice = Arc::new(LiveKitProvider::new(media_url, "devkey", "secret"));
        Self {
            base_url: serve(routes::router(state)).await,
            _dir: dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

/// Serve `app` on a free port for the rest of the test; returns its base URL.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}

/// A LiveKit whose every requested room is open and holds `participants`.
async fn mock_livekit(participants: Value) -> String {
    let app = Router::new().route(
        "/twirp/livekit.RoomService/{method}",
        post(
            move |Path(method): Path<String>, Json(body): Json<Value>| async move {
                Json(match method.as_str() {
                    "ListRooms" => {
                        let rooms: Vec<Value> = body["names"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|name| json!({ "name": name }))
                            .collect();
                        json!({ "rooms": rooms })
                    }
                    "ListParticipants" => json!({ "participants": participants }),
                    other => panic!("unexpected call {other}"),
                })
            },
        ),
    );
    serve(app).await.replace("http://", "ws://")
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

async fn voice_members(server: &TestServer, token: &str, id: Uuid) -> reqwest::Response {
    reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{id}/voice-members")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn members_see_who_is_connected_but_not_in_hidden_channels() {
    // The mock needs Alice's id, which exists only once she registered, so the
    // server gets a media URL first and the mock is started behind it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let media = format!("ws://{}", listener.local_addr().unwrap());
    let server = TestServer::start(&media).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Guild").await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join(&server, &bob.token, &invite.code).await;
    let open = create_channel(&server, &alice.token, srv.id, "open", ChannelKind::Voice).await;
    let hidden = create_channel(&server, &alice.token, srv.id, "hidden", ChannelKind::Voice).await;

    let inner = mock_livekit(json!([
        {
            "identity": alice.user.id,
            "state": "ACTIVE",
            "tracks": [
                { "type": "AUDIO", "source": "MICROPHONE", "muted": true },
                { "type": "VIDEO", "source": "SCREEN_SHARE", "muted": false },
            ],
        },
        { "identity": bob.user.id, "state": "DISCONNECTED", "tracks": [] },
        { "identity": "not-a-member", "state": "ACTIVE", "tracks": [] },
    ]))
    .await
    .replace("ws://", "");
    tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            let mut to = tokio::net::TcpStream::connect(&inner).await.unwrap();
            tokio::spawn(async move { tokio::io::copy_bidirectional(&mut from, &mut to).await });
        }
    });

    // Hide one channel from everyone but the owner.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let everyone = detail.roles.iter().min_by_key(|r| r.position).unwrap();
    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/channels/{}/overrides",
            srv.id, hidden.id
        )))
        .bearer_auth(&alice.token)
        .json(&SetChannelOverridesRequest {
            overrides: vec![ChannelOverride {
                role_id: everyone.id,
                permission: Permissions::VIEW_CHANNEL,
                state: OverrideState::Deny,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());

    // Bob sees Alice in the open channel only, with her state.
    let list: Vec<VoiceChannelMembers> = voice_members(&server, &bob.token, srv.id)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].channel_id, open.id);
    assert_eq!(list[0].members.len(), 1);
    let member = &list[0].members[0];
    assert_eq!(member.user_id, alice.user.id);
    assert_eq!(member.username, alice.user.username);
    assert!(member.muted && member.streaming && !member.camera);

    // The owner sees both channels.
    let list: Vec<VoiceChannelMembers> = voice_members(&server, &alice.token, srv.id)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 2);

    // Someone outside the server sees nothing.
    let refused = voice_members(&server, &mallory.token, srv.id).await;
    assert!(refused.status().is_client_error());
}

#[tokio::test]
async fn an_unreachable_media_server_is_reported() {
    let server = TestServer::start("ws://127.0.0.1:1").await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Guild").await;
    create_channel(&server, &alice.token, srv.id, "talk", ChannelKind::Voice).await;
    let resp = voice_members(&server, &alice.token, srv.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_GATEWAY);
}
