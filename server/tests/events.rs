//! End-to-end tests for scheduled events (ticket #14): the event lifecycle,
//! the MANAGE_EVENTS permission gate, marking interest, the live fan-out of
//! event changes, and the start notice pushed when an event begins.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateEventRequest, CreateRoleRequest, CreateServerRequest, Invite, Permissions,
    RegisterRequest, ScheduledEvent, Server, ServerDetail, ServerEvent, SetInterestRequest,
    SetMemberRolesRequest, UpdateEventRequest,
};
use carbonis_server::{
    events, routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/bots.rs)
// ---------------------------------------------------------------------------

struct TestServer {
    base_url: String,
    state: AppState,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(db_path: &str) -> Self {
        let db = open_db(db_path).await.expect("open db");
        let state = AppState::new(db, Arc::new(Hub::default()));
        let app = routes::router(state.clone());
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
            state,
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

/// Join `token`'s user to `server_id` using `code`.
async fn join_with_invite(server: &TestServer, token: &str, code: &str) {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", code)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "join failed: {}", resp.status());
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

async fn list_events(server: &TestServer, token: &str, server_id: Uuid) -> Vec<ScheduledEvent> {
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}/events")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn create_event(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    body: CreateEventRequest,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/events")))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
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

/// A start time safely in the future so the event shows up as "upcoming".
fn future_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    now + 60 * 60 * 1000 // one hour from now
}

// ---------------------------------------------------------------------------
// a permitted user can create, edit and cancel an event
// ---------------------------------------------------------------------------

#[tokio::test]
async fn event_lifecycle_create_edit_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Events").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    // Create an event tied to a channel.
    let created: ScheduledEvent = create_event(
        &server,
        &alice.token,
        srv.id,
        CreateEventRequest {
            name: "Movie night".into(),
            description: "Pick a film".into(),
            starts_at: future_ms(),
            channel_id: Some(channel_id),
            place: None,
        },
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(created.name, "Movie night");
    assert_eq!(created.channel_id, Some(channel_id));
    assert_eq!(created.created_by, alice.user.id);
    assert_eq!(created.created_by_name, alice.user.username);
    assert!(created.interested.is_empty());

    // It shows up in the upcoming list.
    let events = list_events(&server, &alice.token, srv.id).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, created.id);

    // Edit: rename, move to a free-text place (clearing the channel) and
    // reschedule. An absent field keeps its current value, so only the name is
    // sent here and the rest must survive.
    let edited: ScheduledEvent = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateEventRequest {
            name: Some("Game night".into()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited.name, "Game night");
    assert_eq!(edited.description, "Pick a film", "untouched field kept");
    assert_eq!(edited.channel_id, Some(channel_id), "channel kept");
    assert_eq!(edited.starts_at, created.starts_at, "time kept");

    // Clear the channel and set a place instead.
    let moved: ScheduledEvent = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateEventRequest {
            clear_channel: true,
            place: Some("The lobby".into()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(moved.channel_id, None, "channel cleared");
    assert_eq!(moved.place.as_deref(), Some("The lobby"));

    // Cancel it: it disappears from the list.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    let events = list_events(&server, &alice.token, srv.id).await;
    assert!(events.is_empty(), "cancelled event must be gone");

    // Cancelling again is a 404.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// emptying the place field clears it (ticket #46)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn editing_with_an_empty_place_clears_it() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Events").await;

    // A second member joins so we can check the change reaches everyone.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    let bob = register(&server, "bob@example.com", "password123").await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    // Create an event with a free-text place.
    let created: ScheduledEvent = create_event(
        &server,
        &alice.token,
        srv.id,
        CreateEventRequest {
            name: "Movie night".into(),
            description: String::new(),
            starts_at: future_ms(),
            channel_id: None,
            place: Some("The lobby".into()),
        },
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(created.place.as_deref(), Some("The lobby"));

    // Editing only the name keeps the existing place.
    let edited: ScheduledEvent = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateEventRequest {
            name: Some("Game night".into()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited.name, "Game night");
    assert_eq!(
        edited.place.as_deref(),
        Some("The lobby"),
        "an absent place keeps the current one"
    );

    // Sending an empty place (what the client sends when the field is
    // emptied) clears it for everyone.
    let cleared: ScheduledEvent = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateEventRequest {
            place: Some(String::new()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cleared.place, None, "an empty place clears it");
    assert_eq!(cleared.name, "Game night", "other fields kept");

    let alice_events = list_events(&server, &alice.token, srv.id).await;
    assert_eq!(alice_events[0].place, None);
    let bob_events = list_events(&server, &bob.token, srv.id).await;
    assert_eq!(
        bob_events[0].place, None,
        "the place is gone for all members"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// only permitted members can create events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_permitted_members_may_create_events() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Gated").await;

    // Bob joins but holds no special permissions.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    let body = CreateEventRequest {
        name: "Nope".into(),
        description: String::new(),
        starts_at: future_ms(),
        channel_id: None,
        place: None,
    };

    // Bob cannot create an event.
    let resp = create_event(&server, &bob.token, srv.id, body.clone()).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Nor can he edit or cancel one (create Alice's to target).
    let alice_event: ScheduledEvent = create_event(&server, &alice.token, srv.id, body.clone())
        .await
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .patch(server.url(&format!(
            "/api/servers/{}/events/{}",
            srv.id, alice_event.id
        )))
        .bearer_auth(&bob.token)
        .json(&UpdateEventRequest {
            name: Some("Hijacked".into()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/events/{}",
            srv.id, alice_event.id
        )))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // A non-member cannot create one either.
    let carol = register(&server, "carol@example.com", "password123").await;
    let resp = create_event(&server, &carol.token, srv.id, body.clone()).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/events", srv.id)))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Grant Bob a role with MANAGE_EVENTS; now he can create.
    let role: carbonis_protocol::Role = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateRoleRequest {
            name: "Organisers".into(),
            permissions: Some(Permissions::MANAGE_EVENTS),
            position: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    let resp = create_event(&server, &bob.token, srv.id, body).await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// members can mark and unmark interest, live
// ---------------------------------------------------------------------------

#[tokio::test]
async fn members_mark_and_unmark_interest() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Interest").await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    let event: ScheduledEvent = create_event(
        &server,
        &alice.token,
        srv.id,
        CreateEventRequest {
            name: "Karaoke".into(),
            description: String::new(),
            starts_at: future_ms(),
            channel_id: None,
            place: None,
        },
    )
    .await
    .json()
    .await
    .unwrap();

    // Bob connects so he receives the live interest updates.
    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("ws connect");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // Bob marks interest.
    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/events/{}/interest",
            srv.id, event.id
        )))
        .bearer_auth(&bob.token)
        .json(&SetInterestRequest { interested: true })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // The live update reaches Bob.
    let live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("interest not delivered within 1s");
    match live {
        ServerEvent::EventInterest {
            event_id,
            user_id,
            interested,
            ..
        } => {
            assert_eq!(event_id, event.id);
            assert_eq!(user_id, bob.user.id);
            assert!(interested);
        }
        other => panic!("expected EventInterest, got {other:?}"),
    }

    // The list now shows Bob as interested.
    let events = list_events(&server, &alice.token, srv.id).await;
    let listed = events.iter().find(|e| e.id == event.id).unwrap();
    assert!(listed.interested.contains(&bob.user.id));

    // Bob unmarks interest.
    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/events/{}/interest",
            srv.id, event.id
        )))
        .bearer_auth(&bob.token)
        .json(&SetInterestRequest { interested: false })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    let live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("unmark not delivered within 1s");
    match live {
        ServerEvent::EventInterest { interested, .. } => assert!(!interested),
        other => panic!("expected EventInterest, got {other:?}"),
    }
    let events = list_events(&server, &alice.token, srv.id).await;
    let listed = events.iter().find(|e| e.id == event.id).unwrap();
    assert!(!listed.interested.contains(&bob.user.id));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// event changes are broadcast to every member live
// ---------------------------------------------------------------------------

#[tokio::test]
async fn event_changes_are_broadcast_live() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Broadcast").await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("ws connect");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // Alice creates an event; Bob sees it live.
    let created: ScheduledEvent = create_event(
        &server,
        &alice.token,
        srv.id,
        CreateEventRequest {
            name: "Launch party".into(),
            description: String::new(),
            starts_at: future_ms(),
            channel_id: None,
            place: None,
        },
    )
    .await
    .json()
    .await
    .unwrap();
    let live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("create not delivered within 1s");
    match live {
        ServerEvent::EventCreated { server_id, event } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(event.id, created.id);
        }
        other => panic!("expected EventCreated, got {other:?}"),
    }

    // Alice edits it; Bob sees the update live.
    let edited: ScheduledEvent = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateEventRequest {
            name: Some("Launch party (moved)".into()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("update not delivered within 1s");
    match live {
        ServerEvent::EventUpdated { event, .. } => {
            assert_eq!(event.id, edited.id);
            assert_eq!(event.name, "Launch party (moved)");
        }
        other => panic!("expected EventUpdated, got {other:?}"),
    }

    // Alice cancels it; Bob sees the deletion live.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{}/events/{}", srv.id, created.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    let live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("delete not delivered within 1s");
    match live {
        ServerEvent::EventDeleted { event_id, .. } => assert_eq!(event_id, created.id),
        other => panic!("expected EventDeleted, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a member gets an in-app notice when an event starts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn event_start_notice_is_pushed() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Notice").await;
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    // Run the same start-notice sweep the server binary runs.
    tokio::spawn(events::run(server.state.clone()));

    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("ws connect");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // An event that has just begun (a second ago) is within the notice window.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let event: ScheduledEvent = create_event(
        &server,
        &alice.token,
        srv.id,
        CreateEventRequest {
            name: "Starting now".into(),
            description: String::new(),
            starts_at: now - 1000,
            channel_id: None,
            place: None,
        },
    )
    .await
    .json()
    .await
    .unwrap();

    // Creating the event also fans out an EventCreated; consume it so the next
    // event is the start notice.
    let created_live = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("create not delivered within 1s");
    assert!(
        matches!(created_live, ServerEvent::EventCreated { .. }),
        "got {created_live:?}"
    );

    // The sweep runs every few seconds; wait for the notice to arrive.
    let live = tokio::time::timeout(std::time::Duration::from_secs(10), next_event(&mut ws))
        .await
        .expect("start notice not delivered within 10s");
    match live {
        ServerEvent::EventStarting {
            server_id,
            event: started,
        } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(started.id, event.id);
            assert_eq!(started.name, "Starting now");
        }
        other => panic!("expected EventStarting, got {other:?}"),
    }

    server.stop().await;
}
