//! End-to-end tests for the Carbonis server: authentication, membership,
//! live messaging, catch-up, persistence and the security guarantees from the
//! ticket (NFR-2).

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateChannelRequest, CreateServerRequest, ErrorBody, Invite, LoginRequest,
    Message, MessagesResponse, RegisterRequest, SendMessageRequest, Server, ServerDetail,
    ServerEvent,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers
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

async fn login(server: &TestServer, email: &str, password: &str) -> AuthResponse {
    let client = reqwest::Client::new();
    let resp = client
        .post(server.url("/api/login"))
        .json(&LoginRequest {
            email: email.into(),
            password: password.into(),
        })
        .send()
        .await
        .expect("login request");
    assert!(
        resp.status().is_success(),
        "login failed: {}",
        resp.status()
    );
    resp.json().await.expect("login body")
}

async fn get_json(
    server: &TestServer,
    path: &str,
    token: &str,
) -> reqwest::Result<reqwest::Response> {
    reqwest::Client::new()
        .get(server.url(path))
        .bearer_auth(token)
        .send()
        .await
}

// ---------------------------------------------------------------------------
// FR-3: register, sign in, sign out
// ---------------------------------------------------------------------------

#[tokio::test]
async fn register_signin_signout() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

    // Register.
    let auth = register(&server, "alice@example.com", "password123").await;
    assert_eq!(auth.user.email, "alice@example.com");
    assert_eq!(auth.user.username, "alice"); // derived from the email
    assert!(!auth.token.is_empty());

    // Sign in again to get a fresh token.
    let auth2 = login(&server, "alice@example.com", "password123").await;
    assert_ne!(auth2.token, auth.token);

    // The token works.
    let resp = get_json(&server, "/api/me", &auth2.token).await.unwrap();
    assert!(resp.status().is_success());

    // Sign out invalidates the token.
    let client = reqwest::Client::new();
    let resp = client
        .post(server.url("/api/logout"))
        .bearer_auth(&auth2.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let resp = get_json(&server, "/api/me", &auth2.token).await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

#[tokio::test]
async fn wrong_password_is_rejected() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;
    register(&server, "bob@example.com", "password123").await;

    let client = reqwest::Client::new();
    let resp = client
        .post(server.url("/api/login"))
        .json(&LoginRequest {
            email: "bob@example.com".into(),
            password: "wrong-password".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-3: create server, add channel, invite by link
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_server_channel_and_invite_join() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    // Alice creates a server.
    let client = reqwest::Client::new();
    let resp = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "My Game".into(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let srv: Server = resp.json().await.unwrap();
    assert_eq!(srv.name, "My Game");

    // The server starts with a #general channel.
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.channels.len(), 1);
    assert_eq!(detail.channels[0].name, "general");

    // Alice adds another text channel.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateChannelRequest {
            name: "Dev".into(),
            kind: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let channel: carbonis_protocol::Channel = resp.json().await.unwrap();
    assert_eq!(channel.name, "dev");

    // Alice creates an invite.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let invite: Invite = resp.json().await.unwrap();
    assert!(!invite.code.is_empty());

    // Bob joins with the invite code (and also via a full link).
    let resp = client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let joined: ServerDetail = resp.json().await.unwrap();
    assert_eq!(joined.server.id, srv.id);
    assert_eq!(joined.channels.len(), 2);

    // Bob now sees the server in his list.
    let servers: Vec<Server> = client
        .get(server.url("/api/servers"))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(servers.iter().any(|s| s.id == srv.id));

    // Both are members.
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.members.len(), 2);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: non-members and unauthenticated callers are refused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_member_cannot_read_or_post() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;

    // Alice creates a server (and its #general channel).
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Secret".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let channel_id = detail.channels[0].id;

    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);

    // Mallory is not a member: reading history is forbidden.
    let resp = client
        .get(server.url(&messages_path))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Posting is forbidden too.
    let resp = client
        .post(server.url(&messages_path))
        .bearer_auth(&mallory.token)
        .json(&SendMessageRequest {
            content: "pwned".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Reading the server detail is forbidden.
    let resp = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401, not 403.
    let resp = client.get(server.url(&messages_path)).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = client
        .post(server.url(&messages_path))
        .json(&SendMessageRequest {
            content: "pwned".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

#[tokio::test]
async fn websocket_requires_valid_token() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;

    // No token: the upgrade is refused.
    let err = tokio_tungstenite::connect_async(server.ws_url(None))
        .await
        .expect_err("ws without token must be refused");
    assert!(
        format!("{err:?}").contains("401") || format!("{err:?}").contains("Http"),
        "unexpected error: {err:?}"
    );

    // Invalid token: also refused.
    let err = tokio_tungstenite::connect_async(server.ws_url(Some("not-a-real-token")))
        .await
        .expect_err("ws with bad token must be refused");
    assert!(format!("{err:?}").contains("401") || format!("{err:?}").contains("Http"));

    // Valid token: connects (the upgrade answers 101 Switching Protocols).
    let (_ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&alice.token)))
        .await
        .expect("ws with valid token must connect");
    assert_eq!(resp.status().as_u16(), 101);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-3 + NFR-1: live messages over the WebSocket
// ---------------------------------------------------------------------------

#[tokio::test]
async fn message_is_delivered_live_to_members() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    // Alice creates a server; Bob joins.
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Live".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let channel_id = detail.channels[0].id;
    let invite: Invite = client
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();

    // Bob connects over the WebSocket.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws");

    // The first event is Ready.
    let first = next_event(&mut ws).await;
    assert!(
        matches!(first, ServerEvent::Ready),
        "expected Ready, got {first:?}"
    );

    // Alice posts a message.
    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);
    let posted: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "hello bob".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted.content, "hello bob");

    // Bob receives it live, well within the 1s budget.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("message not delivered within 1s");
    match received {
        ServerEvent::MessageCreated {
            channel_id: cid,
            message,
            ..
        } => {
            assert_eq!(cid, channel_id);
            assert_eq!(message.content, "hello bob");
            assert_eq!(message.author_id, alice.user.id);
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    server.stop().await;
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

// ---------------------------------------------------------------------------
// catch-up after a drop (the `since` parameter)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn catchup_returns_missed_messages() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Catchup".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let channel_id = detail.channels[0].id;
    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);

    // Post two messages; remember the first id.
    let m1: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "first".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _m2: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "second".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Catch up from m1: only "second" comes back.
    let page: MessagesResponse = client
        .get(server.url(&format!("{messages_path}?since={}", m1.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].content, "second");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// history survives a server restart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_persists_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db_str = db_path.to_str().unwrap().to_string();

    // First run: register, create a server, post a message.
    {
        let server = TestServer::start(&db_str).await;
        let alice = register(&server, "alice@example.com", "password123").await;
        let client = reqwest::Client::new();
        let srv: Server = client
            .post(server.url("/api/servers"))
            .bearer_auth(&alice.token)
            .json(&CreateServerRequest {
                name: "Persist".into(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let detail: ServerDetail = client
            .get(server.url(&format!("/api/servers/{}", srv.id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let channel_id = detail.channels[0].id;
        client
            .post(server.url(&format!(
                "/api/servers/{}/channels/{}/messages",
                srv.id, channel_id
            )))
            .bearer_auth(&alice.token)
            .json(&SendMessageRequest {
                content: "remember me".into(),
            })
            .send()
            .await
            .unwrap();
        server.stop().await;
    }

    // Second run against the same database: the message is still there.
    {
        let server = TestServer::start(&db_str).await;
        let alice = login(&server, "alice@example.com", "password123").await;
        let client = reqwest::Client::new();
        let servers: Vec<Server> = client
            .get(server.url("/api/servers"))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(servers.len(), 1);
        let detail: ServerDetail = client
            .get(server.url(&format!("/api/servers/{}", servers[0].id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let channel_id = detail.channels[0].id;
        let page: MessagesResponse = client
            .get(server.url(&format!(
                "/api/servers/{}/channels/{}/messages",
                servers[0].id, channel_id
            )))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].content, "remember me");
        server.stop().await;
    }
}

// ---------------------------------------------------------------------------
// NFR-2: passwords are stored only as salted argon2 hashes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn passwords_are_stored_as_argon2_hashes() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let db_path = tmp.path().to_str().unwrap().to_string();
    let server = TestServer::start(&db_path).await;

    let password = "super-secret-123";
    register(&server, "alice@example.com", password).await;

    // Read the stored hash straight from the database.
    let db = open_db(&db_path).await.unwrap();
    let row: (String,) = sqlx::query_as("SELECT password_hash FROM users WHERE email = ?")
        .bind("alice@example.com")
        .fetch_one(&db)
        .await
        .unwrap();
    let hash = row.0;
    assert!(
        hash.starts_with("$argon2"),
        "password not stored as an argon2 hash: {hash}"
    );
    assert!(
        !hash.contains(password),
        "plaintext password leaked into the hash"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: user content is never interpreted (stored and returned verbatim)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn message_content_is_returned_verbatim() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest { name: "Xss".into() })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let channel_id = detail.channels[0].id;

    // A payload that would execute as script in an HTML context.
    let payload = "<script>alert('xss')</script>";
    let posted: Message = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, channel_id
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: payload.into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted.content, payload);

    // And it comes back byte-for-byte from history (the client renders it as
    // plain text, so it can never run).
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages[0].content, payload);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// pagination
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_is_paginated() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Paging".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let channel_id = detail.channels[0].id;
    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);

    // Post 5 messages.
    let mut ids = Vec::new();
    for i in 0..5 {
        let m: Message = client
            .post(server.url(&messages_path))
            .bearer_auth(&alice.token)
            .json(&SendMessageRequest {
                content: format!("msg {i}"),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        ids.push(m.id);
    }

    // First page (limit 2): the two newest, has_more true.
    let page: MessagesResponse = client
        .get(server.url(&format!("{messages_path}?limit=2")))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 2);
    assert!(page.has_more);
    assert_eq!(page.messages[0].content, "msg 3"); // oldest first
    assert_eq!(page.messages[1].content, "msg 4");

    // Page before the first one: msg 1 and 2 (msg 0 is still older, so
    // has_more stays true).
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "{messages_path}?limit=2&before={}",
            page.messages[0].id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[0].content, "msg 1");
    assert_eq!(page.messages[1].content, "msg 2");
    assert!(page.has_more);

    // The last page: only msg 0, and nothing older.
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "{messages_path}?limit=2&before={}",
            page.messages[0].id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].content, "msg 0");
    assert!(!page.has_more);

    let _ = ids;
    server.stop().await;
}

// Keep the unused-import warning away for types used only in some tests.
#[allow(dead_code)]
fn _types(_: Uuid, _: ErrorBody) {}
