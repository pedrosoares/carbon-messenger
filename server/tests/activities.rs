//! End-to-end tests for Activities (ticket #17): starting an embedded game in
//! a channel, a second member joining, the message relay between participants,
//! and the security guarantees (no token leak, permission enforcement).

use std::sync::Arc;

use carbonis_protocol::{
    Activity, ActivityParticipant, AuthResponse, ClientEvent, CreateActivityRequest,
    CreateServerRequest, Invite, RegisterRequest, RunningActivity, Server, ServerDetail,
    ServerEvent,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::{SinkExt, StreamExt};
use uuid::Uuid;

/// The id of the built-in example activity seeded by migration 0012.
const EXAMPLE_ACTIVITY_ID: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0017);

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
    assert!(resp.status().is_success(), "register failed");
    resp.json().await.expect("register body")
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next_event(ws: &mut Ws) -> ServerEvent {
    loop {
        let msg = ws.next().await.expect("ws message").expect("ws error");
        if let tokio_tungstenite::tungstenite::Message::Text(text) = msg {
            return serde_json::from_str(text.as_str()).expect("valid event json");
        }
    }
}

/// Connect and consume the initial `Ready` event.
async fn connect(server: &TestServer, token: &str) -> Ws {
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(token)))
        .await
        .expect("ws connect");
    let first = next_event(&mut ws).await;
    assert!(
        matches!(first, ServerEvent::Ready),
        "expected Ready, got {first:?}"
    );
    ws
}

async fn send_event(ws: &mut Ws, event: &ClientEvent) {
    let json = serde_json::to_string(event).expect("serialize client event");
    ws.send(tokio_tungstenite::tungstenite::Message::Text(json.into()))
        .await
        .expect("send client event");
}

/// Set up a server with one channel and return (server_id, channel_id).
async fn setup_server_with_channel(server: &TestServer, owner: &AuthResponse) -> (Uuid, Uuid) {
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&owner.token)
        .json(&CreateServerRequest {
            name: "Activities".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&owner.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (srv.id, detail.channels[0].id)
}

async fn invite_join(server: &TestServer, owner: &AuthResponse, guest: &AuthResponse) -> Invite {
    let client = reqwest::Client::new();
    let servers: Vec<Server> = client
        .get(server.url("/api/servers"))
        .bearer_auth(&owner.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let invite: Invite = client
        .post(server.url(&format!("/api/servers/{}/invites", servers[0].id)))
        .bearer_auth(&owner.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&guest.token)
        .send()
        .await
        .unwrap();
    invite
}

// ---------------------------------------------------------------------------
// FR-15: a member starts the example activity and a second member joins
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_starts_activity_and_second_member_joins() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let (server_id, channel_id) = setup_server_with_channel(&server, &alice).await;
    invite_join(&server, &alice, &bob).await;

    // Both connect over the WebSocket.
    let mut alice_ws = connect(&server, &alice.token).await;
    let mut bob_ws = connect(&server, &bob.token).await;

    // Alice starts the example activity.
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;

    // Alice sees the activity start with herself as the only participant.
    let started =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see ActivityStarted");
    match started {
        ServerEvent::ActivityStarted {
            server_id: sid,
            channel_id: cid,
            activity,
            participants,
        } => {
            assert_eq!(sid, server_id);
            assert_eq!(cid, channel_id);
            assert_eq!(activity.id, EXAMPLE_ACTIVITY_ID);
            assert_eq!(participants.len(), 1);
            assert_eq!(participants[0].user_id, alice.user.id);
        }
        other => panic!("expected ActivityStarted, got {other:?}"),
    }

    // Bob joins the same activity.
    send_event(
        &mut bob_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;

    // Bob sees the activity with both participants.
    let bob_started =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut bob_ws))
            .await
            .expect("bob did not see ActivityJoined");
    match bob_started {
        ServerEvent::ActivityJoined {
            activity_id,
            participants,
            ..
        } => {
            assert_eq!(activity_id, EXAMPLE_ACTIVITY_ID);
            assert_eq!(participants.len(), 2);
            let ids: Vec<Uuid> = participants.iter().map(|p| p.user_id).collect();
            assert!(ids.contains(&alice.user.id));
            assert!(ids.contains(&bob.user.id));
        }
        other => panic!("expected ActivityJoined, got {other:?}"),
    }

    // Alice also learns about Bob joining.
    let alice_sees_bob =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see Bob join");
    match alice_sees_bob {
        ServerEvent::ActivityJoined { participants, .. } => {
            assert_eq!(participants.len(), 2);
        }
        other => panic!("expected ActivityJoined for alice, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-15: an action by one participant is seen by the other
// ---------------------------------------------------------------------------

#[tokio::test]
async fn action_by_one_participant_is_seen_by_the_other() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let (server_id, channel_id) = setup_server_with_channel(&server, &alice).await;
    invite_join(&server, &alice, &bob).await;

    let mut alice_ws = connect(&server, &alice.token).await;
    let mut bob_ws = connect(&server, &bob.token).await;

    // Alice starts the example activity. Wait for her to be told it started,
    // which proves the server has processed her join and she is the first
    // participant. The two sockets are processed concurrently by the server,
    // so the joins must be sequenced or the event order is not deterministic.
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let started =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see ActivityStarted");
    assert!(
        matches!(started, ServerEvent::ActivityStarted { .. }),
        "expected ActivityStarted, got {started:?}"
    );

    // Bob joins the running activity. Wait for him to be told he joined.
    send_event(
        &mut bob_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let joined = tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut bob_ws))
        .await
        .expect("bob did not see ActivityJoined");
    assert!(
        matches!(joined, ServerEvent::ActivityJoined { .. }),
        "expected ActivityJoined, got {joined:?}"
    );

    // Alice also receives Bob's join notification.
    let alice_sees =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see Bob join");
    assert!(
        matches!(alice_sees, ServerEvent::ActivityJoined { .. }),
        "expected ActivityJoined, got {alice_sees:?}"
    );

    // Alice sends an activity message (a drawing stroke, in the real app).
    let payload = serde_json::json!({ "type": "stroke", "color": "#ff0000" });
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityMessage {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
            payload: payload.clone(),
        },
    )
    .await;

    // Bob sees it, with Alice as the sender.
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut bob_ws))
        .await
        .expect("bob did not see the activity message");
    match received {
        ServerEvent::ActivityMessage {
            server_id: sid,
            channel_id: cid,
            activity_id,
            from,
            payload: got,
        } => {
            assert_eq!(sid, server_id);
            assert_eq!(cid, channel_id);
            assert_eq!(activity_id, EXAMPLE_ACTIVITY_ID);
            assert_eq!(from.user_id, alice.user.id);
            assert_eq!(from.username, "alice");
            assert_eq!(got, payload);
        }
        other => panic!("expected ActivityMessage, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: users without permission to view the channel cannot join
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_member_cannot_join_activity() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;
    let (server_id, channel_id) = setup_server_with_channel(&server, &alice).await;

    // Alice starts the activity.
    let mut alice_ws = connect(&server, &alice.token).await;
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
        .await
        .expect("alice join event");

    // Mallory is not a member: she cannot even see the channel's activities.
    let client = reqwest::Client::new();
    let resp = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/activities",
            server_id, channel_id
        )))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Mallory connects and tries to join anyway.
    let mut mallory_ws = connect(&server, &mallory.token).await;
    send_event(
        &mut mallory_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;

    // Alice's participant list must not grow: query the running activities.
    let running: Vec<RunningActivity> = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/activities",
            server_id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].activity.id, EXAMPLE_ACTIVITY_ID);
    assert_eq!(running[0].participants.len(), 1);
    assert_eq!(running[0].participants[0].user_id, alice.user.id);

    // And Alice receives no join notification for Mallory.
    // (We assert the participant list above; a stray event would be a bug.)

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: the activity cannot read the user's token
// ---------------------------------------------------------------------------

#[tokio::test]
async fn activity_events_and_html_do_not_leak_the_token() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let (_server_id, channel_id) = setup_server_with_channel(&server, &alice).await;

    let mut alice_ws = connect(&server, &alice.token).await;
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let started =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("join event");

    // The event JSON must not contain the session token.
    let event_json = serde_json::to_string(&started).unwrap();
    assert!(
        !event_json.contains(&alice.token),
        "activity event leaked the token: {event_json}"
    );

    // The example activity HTML must not contain the token either.
    let client = reqwest::Client::new();
    let html = client
        .get(server.url("/activities/example"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !html.contains(&alice.token),
        "example activity HTML leaked the token"
    );
    // The HTML is served and is a real page.
    assert!(html.contains("Shared Canvas"));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// The example activity is seeded and listed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn example_activity_is_seeded_and_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;

    let client = reqwest::Client::new();
    let activities: Vec<Activity> = client
        .get(server.url("/api/activities"))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        activities.iter().any(|a| a.id == EXAMPLE_ACTIVITY_ID),
        "example activity not seeded: {activities:?}"
    );

    // Unauthenticated callers cannot list activities.
    let resp = client
        .get(server.url("/api/activities"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: only http/https URLs may be registered (no file:, javascript:, ...)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_activity_rejects_unsafe_urls() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();

    for bad in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,x",
    ] {
        let resp = client
            .post(server.url("/api/activities"))
            .bearer_auth(&alice.token)
            .json(&CreateActivityRequest {
                name: "evil".into(),
                url: bad.into(),
                description: String::new(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "unsafe url {bad} was accepted"
        );
    }

    // A safe http URL is accepted.
    let resp = client
        .post(server.url("/api/activities"))
        .bearer_auth(&alice.token)
        .json(&CreateActivityRequest {
            name: "Safe".into(),
            url: "https://example.com/game".into(),
            description: "a game".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let created: Activity = resp.json().await.unwrap();
    assert_eq!(created.url, "https://example.com/game");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// Leaving an activity removes the participant
// ---------------------------------------------------------------------------

#[tokio::test]
async fn leaving_an_activity_updates_the_participant_list() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let (server_id, channel_id) = setup_server_with_channel(&server, &alice).await;
    invite_join(&server, &alice, &bob).await;

    let mut alice_ws = connect(&server, &alice.token).await;
    let mut bob_ws = connect(&server, &bob.token).await;

    // Alice starts the example activity, then Bob joins. The two sockets are
    // processed concurrently by the server, so the joins are sequenced (wait
    // for each join to be acknowledged) to keep the event order deterministic.
    send_event(
        &mut alice_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let started =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see ActivityStarted");
    assert!(
        matches!(started, ServerEvent::ActivityStarted { .. }),
        "expected ActivityStarted, got {started:?}"
    );

    send_event(
        &mut bob_ws,
        &ClientEvent::ActivityJoin {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;
    let joined = tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut bob_ws))
        .await
        .expect("bob did not see ActivityJoined");
    assert!(
        matches!(joined, ServerEvent::ActivityJoined { .. }),
        "expected ActivityJoined, got {joined:?}"
    );

    // Alice also receives Bob's join notification.
    let alice_sees =
        tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
            .await
            .expect("alice did not see Bob join");
    assert!(
        matches!(alice_sees, ServerEvent::ActivityJoined { .. }),
        "expected ActivityJoined, got {alice_sees:?}"
    );

    // Bob leaves.
    send_event(
        &mut bob_ws,
        &ClientEvent::ActivityLeave {
            channel_id,
            activity_id: EXAMPLE_ACTIVITY_ID,
        },
    )
    .await;

    // Alice sees Bob leave.
    let left = tokio::time::timeout(std::time::Duration::from_secs(2), next_event(&mut alice_ws))
        .await
        .expect("alice did not see Bob leave");
    match left {
        ServerEvent::ActivityLeft { user_id, .. } => assert_eq!(user_id, bob.user.id),
        other => panic!("expected ActivityLeft, got {other:?}"),
    }

    // The running list now has only Alice.
    let client = reqwest::Client::new();
    let running: Vec<RunningActivity> = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/activities",
            server_id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].participants.len(), 1);
    assert_eq!(running[0].participants[0].user_id, alice.user.id);

    server.stop().await;
}

// Keep the import used even if a test changes.
#[allow(dead_code)]
fn _assert_participant_type(_p: ActivityParticipant) {}
