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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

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
            reply_to: None,
            attachment_ids: Vec::new(),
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
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

#[tokio::test]
async fn websocket_requires_valid_token() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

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
            reply_to: None,
            attachment_ids: Vec::new(),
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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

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
            reply_to: None,
            attachment_ids: Vec::new(),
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
            reply_to: None,
            attachment_ids: Vec::new(),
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
                reply_to: None,
                attachment_ids: Vec::new(),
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
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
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
            reply_to: None,
            attachment_ids: Vec::new(),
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
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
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
                reply_to: None,
                attachment_ids: Vec::new(),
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

// ---------------------------------------------------------------------------
// FR-2: roles — create, edit, order, delete, assign, persist
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_manages_roles_and_they_persist() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db_str = db_path.to_str().unwrap().to_string();

    let role_id;
    // First run: the owner creates, edits, orders and deletes roles.
    {
        let server = TestServer::start(&db_str).await;
        let alice = register(&server, "alice@example.com", "password123").await;
        let client = reqwest::Client::new();
        let srv: Server = client
            .post(server.url("/api/servers"))
            .bearer_auth(&alice.token)
            .json(&CreateServerRequest {
                name: "Roles".into(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        // Every server starts with the managed @everyone role.
        let detail: ServerDetail = client
            .get(server.url(&format!("/api/servers/{}", srv.id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail.roles.len(), 1);
        assert_eq!(detail.roles[0].name, "@everyone");
        assert!(detail.roles[0].managed);
        assert!(detail.roles[0]
            .permissions
            .contains(carbonis_protocol::Permissions::POST_MESSAGE));

        // The owner creates a role with server-wide permissions.
        let resp = client
            .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::CreateRoleRequest {
                name: "Moderator".into(),
                permissions: Some(
                    carbonis_protocol::Permissions::MANAGE_ROLES
                        | carbonis_protocol::Permissions::KICK_MEMBERS,
                ),
                position: None,
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let role: carbonis_protocol::Role = resp.json().await.unwrap();
        role_id = role.id;
        assert_eq!(role.name, "Moderator");
        assert!(role
            .permissions
            .contains(carbonis_protocol::Permissions::MANAGE_ROLES));
        // New roles go on top of @everyone.
        assert!(role.position > detail.roles[0].position);

        // The owner edits the role: name, permissions and position.
        let resp = client
            .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, role.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::UpdateRoleRequest {
                name: Some("Mods".into()),
                permissions: Some(carbonis_protocol::Permissions::BAN_MEMBERS),
                position: Some(3),
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let role: carbonis_protocol::Role = resp.json().await.unwrap();
        assert_eq!(role.name, "Mods");
        assert_eq!(
            role.permissions,
            carbonis_protocol::Permissions::BAN_MEMBERS
        );
        assert_eq!(role.position, 3);

        // Roles are listed ordered by position.
        let roles: Vec<carbonis_protocol::Role> = client
            .get(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(roles.len(), 2);
        assert_eq!(roles[0].name, "@everyone");
        assert_eq!(roles[1].name, "Mods");

        // The @everyone role cannot be deleted.
        let resp = client
            .delete(server.url(&format!(
                "/api/servers/{}/roles/{}",
                srv.id, detail.roles[0].id
            )))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

        // A second role is created and then deleted.
        let temp: carbonis_protocol::Role = client
            .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::CreateRoleRequest {
                name: "Temp".into(),
                permissions: None,
                position: Some(1),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let resp = client
            .delete(server.url(&format!("/api/servers/{}/roles/{}", srv.id, temp.id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
        let roles: Vec<carbonis_protocol::Role> = client
            .get(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(roles.len(), 2); // @everyone + Mods

        server.stop().await;
    }

    // Second run against the same database: the role and its permissions
    // survived the restart.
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
        let detail: ServerDetail = client
            .get(server.url(&format!("/api/servers/{}", servers[0].id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let role = detail.roles.iter().find(|r| r.id == role_id).unwrap();
        assert_eq!(role.name, "Mods");
        assert_eq!(
            role.permissions,
            carbonis_protocol::Permissions::BAN_MEMBERS
        );
        assert_eq!(role.position, 3);
        server.stop().await;
    }
}

// ---------------------------------------------------------------------------
// FR-2: assigning roles to members, live permission changes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_gains_and_loses_abilities_without_reconnecting() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    // Alice creates a server; Bob joins.
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Live Roles".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    // Bob connects over the WebSocket and stays connected the whole time.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready));

    // Bob has no MANAGE_ROLES: creating a role is forbidden.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Sneaky".into(),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Alice creates a role with MANAGE_ROLES and assigns it to Bob.
    let role: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Manager".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(5),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Bob sees the role appear live.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("RoleCreated not delivered within 1s");
    match received {
        ServerEvent::RoleCreated { server_id, role: r } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(r.id, role.id);
        }
        other => panic!("expected RoleCreated, got {other:?}"),
    }

    let resp = client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![role.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob sees the assignment live, without reconnecting.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("MemberRolesUpdated not delivered within 1s");
    match received {
        ServerEvent::MemberRolesUpdated {
            server_id,
            user_id,
            role_ids,
        } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(user_id, bob.user.id);
            assert_eq!(role_ids, vec![role.id]);
        }
        other => panic!("expected MemberRolesUpdated, got {other:?}"),
    }

    // Bob can now manage roles: creating one succeeds.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Helper".into(),
            permissions: None,
            position: Some(1),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob's own role creation is broadcast to him too; consume it so the
    // next event read below lines up.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("RoleCreated not delivered within 1s");
    assert!(matches!(received, ServerEvent::RoleCreated { .. }));

    // Alice takes the role away.
    let resp = client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest { role_ids: vec![] })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("MemberRolesUpdated not delivered within 1s");
    assert!(matches!(received, ServerEvent::MemberRolesUpdated { .. }));

    // Bob lost the ability again: creating a role is forbidden.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Sneaky".into(),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-2: role hierarchy — managers cannot touch higher roles or grant more
// ---------------------------------------------------------------------------

#[tokio::test]
async fn role_manager_cannot_edit_higher_role_or_over_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Hierarchy".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    // The owner creates a high role (position 10) and a low role (position 1),
    // both with MANAGE_ROLES, and gives Bob the low one.
    let boss: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Boss".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(10),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mod_role: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Mod".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(5),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let junior: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Junior".into(),
            permissions: None,
            position: Some(1),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![mod_role.id],
        })
        .send()
        .await
        .unwrap();

    // Bob cannot edit the higher "Boss" role.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, boss.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Hijacked".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot delete the higher "Boss" role.
    let resp = client
        .delete(server.url(&format!("/api/servers/{}/roles/{}", srv.id, boss.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot edit his own role (it is not strictly below his highest).
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, mod_role.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Supermod".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot grant a permission he does not hold (BAN_MEMBERS).
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Overpowered".into(),
            permissions: Some(carbonis_protocol::Permissions::BAN_MEMBERS),
            position: Some(2),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot grant a permission he does not hold by editing a role.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, junior.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(carbonis_protocol::Permissions::BAN_MEMBERS),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot create a role at or above his own highest role.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Top".into(),
            permissions: None,
            position: Some(10),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot assign the higher "Boss" role to anyone.
    let resp = client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![boss.id],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob CAN edit the lower "Junior" role and grant a permission he holds.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, junior.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Junior Mod".into()),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(2),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let role: carbonis_protocol::Role = resp.json().await.unwrap();
    assert_eq!(role.name, "Junior Mod");
    assert!(role
        .permissions
        .contains(carbonis_protocol::Permissions::MANAGE_ROLES));

    // The owner can still edit the higher role.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, boss.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Boss".into()),
            permissions: None,
            position: Some(11),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-2: per-channel role overrides
// ---------------------------------------------------------------------------

fn overrides_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/overrides",
        server_id, channel_id
    )
}

#[tokio::test]
async fn channel_overrides_owner_sets_and_persists() {
    let tmp = tempfile::tempdir().unwrap();
    let db_str = tmp.path().join("carbonis.db").to_str().unwrap().to_string();

    let role_id;
    let channel_id;
    // First run: the owner sets overrides on a channel.
    {
        let server = TestServer::start(&db_str).await;
        let alice = register(&server, "alice@example.com", "password123").await;
        let client = reqwest::Client::new();
        let srv: Server = client
            .post(server.url("/api/servers"))
            .bearer_auth(&alice.token)
            .json(&CreateServerRequest {
                name: "Overrides".into(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let channel: carbonis_protocol::Channel = client
            .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
            .bearer_auth(&alice.token)
            .json(&CreateChannelRequest {
                name: "staff".into(),
                kind: None,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        channel_id = channel.id;
        let role: carbonis_protocol::Role = client
            .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::CreateRoleRequest {
                name: "Tester".into(),
                permissions: None,
                position: Some(5),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        role_id = role.id;

        // A channel with no overrides yet returns an empty list.
        let overrides: Vec<carbonis_protocol::ChannelOverride> = client
            .get(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(overrides.is_empty());

        // The owner denies Post Message and allows View Channel for the role.
        let resp = client
            .put(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::SetChannelOverridesRequest {
                overrides: vec![
                    carbonis_protocol::ChannelOverride {
                        role_id,
                        permission: carbonis_protocol::Permissions::POST_MESSAGE,
                        state: carbonis_protocol::OverrideState::Deny,
                    },
                    carbonis_protocol::ChannelOverride {
                        role_id,
                        permission: carbonis_protocol::Permissions::VIEW_CHANNEL,
                        state: carbonis_protocol::OverrideState::Allow,
                    },
                ],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

        // The choices come back when the settings are reopened.
        let overrides: Vec<carbonis_protocol::ChannelOverride> = client
            .get(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(overrides.len(), 2);
        let post = overrides
            .iter()
            .find(|o| o.permission == carbonis_protocol::Permissions::POST_MESSAGE)
            .unwrap();
        assert_eq!(post.role_id, role_id);
        assert_eq!(post.state, carbonis_protocol::OverrideState::Deny);
        let view = overrides
            .iter()
            .find(|o| o.permission == carbonis_protocol::Permissions::VIEW_CHANNEL)
            .unwrap();
        assert_eq!(view.state, carbonis_protocol::OverrideState::Allow);

        // Setting everything back to inherit clears the stored rows.
        let resp = client
            .put(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::SetChannelOverridesRequest {
                overrides: vec![carbonis_protocol::ChannelOverride {
                    role_id,
                    permission: carbonis_protocol::Permissions::POST_MESSAGE,
                    state: carbonis_protocol::OverrideState::Inherit,
                }],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
        let overrides: Vec<carbonis_protocol::ChannelOverride> = client
            .get(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(overrides.is_empty());

        // Set one again so the restart below has something to find.
        let resp = client
            .put(server.url(&overrides_path(srv.id, channel_id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::SetChannelOverridesRequest {
                overrides: vec![carbonis_protocol::ChannelOverride {
                    role_id,
                    permission: carbonis_protocol::Permissions::POST_MESSAGE,
                    state: carbonis_protocol::OverrideState::Deny,
                }],
            })
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

        server.stop().await;
    }

    // Second run against the same database: the override survived the restart.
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
        let overrides: Vec<carbonis_protocol::ChannelOverride> = client
            .get(server.url(&overrides_path(servers[0].id, channel_id)))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides[0].role_id, role_id);
        assert_eq!(
            overrides[0].permission,
            carbonis_protocol::Permissions::POST_MESSAGE
        );
        assert_eq!(overrides[0].state, carbonis_protocol::OverrideState::Deny);
        server.stop().await;
    }
}

#[tokio::test]
async fn channel_override_blocks_posting_without_reconnecting() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Locked".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = detail
        .channels
        .iter()
        .find(|c| c.name == "general")
        .unwrap();
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();

    // Bob connects over the WebSocket and stays connected the whole time.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready));

    // Baseline: Bob can post in #general.
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, general.id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "hello".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob's own message comes back to him live; consume it so the next read
    // lines up with the override change below.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("MessageCreated not delivered within 1s");
    assert!(matches!(received, ServerEvent::MessageCreated { .. }));

    // Alice denies Post Message for @everyone in #general.
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: everyone.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Deny,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob sees the change live, without reconnecting.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("ChannelOverridesUpdated not delivered within 1s");
    match received {
        ServerEvent::ChannelOverridesUpdated {
            server_id,
            channel_id,
            overrides,
        } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(channel_id, general.id);
            assert_eq!(overrides.len(), 1);
            assert_eq!(overrides[0].role_id, everyone.id);
            assert_eq!(
                overrides[0].permission,
                carbonis_protocol::Permissions::POST_MESSAGE
            );
            assert_eq!(overrides[0].state, carbonis_protocol::OverrideState::Deny);
        }
        other => panic!("expected ChannelOverridesUpdated, got {other:?}"),
    }

    // Bob can no longer post in #general.
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, general.id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "blocked".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The override is per channel: Bob can still post in another channel.
    let other: carbonis_protocol::Channel = client
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateChannelRequest {
            name: "other".into(),
            kind: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, other.id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "still fine".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Alice sets the override back to inherit: Bob can post again.
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: everyone.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Inherit,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, general.id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "back".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

#[tokio::test]
async fn channel_overrides_refuse_unauthorized() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Refused".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = detail
        .channels
        .iter()
        .find(|c| c.name == "general")
        .unwrap();

    // Bob has no Manage Roles: reading and writing overrides is refused.
    let resp = client
        .get(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest { overrides: vec![] })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // A channel from another server is not found under this server.
    let other: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Elsewhere".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = client
        .get(server.url(&overrides_path(srv.id, other.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    let resp = client
        .put(server.url(&overrides_path(srv.id, other.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest { overrides: vec![] })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // An unauthenticated caller is refused too.
    let resp = client
        .get(server.url(&overrides_path(srv.id, general.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

#[tokio::test]
async fn role_manager_cannot_override_higher_role_or_unheld_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Hierarchy Overrides".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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

    // The owner creates a high role (position 10) and a low role (position 1),
    // both with MANAGE_ROLES, and gives Bob the low one.
    let boss: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Boss".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(10),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mod_role: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Mod".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(5),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let junior: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Junior".into(),
            permissions: None,
            position: Some(1),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![mod_role.id],
        })
        .send()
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
    let general = detail
        .channels
        .iter()
        .find(|c| c.name == "general")
        .unwrap();
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();

    // Bob cannot override the higher "Boss" role.
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: boss.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Deny,
            }],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot override his own role (it is not strictly below his highest).
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: mod_role.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Deny,
            }],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The owner removes Post Message from @everyone, so Bob no longer holds
    // it and cannot grant it to anyone.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, everyone.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(
                carbonis_protocol::Permissions::VIEW_SERVER
                    | carbonis_protocol::Permissions::VIEW_CHANNEL
                    | carbonis_protocol::Permissions::CREATE_CHANNEL
                    | carbonis_protocol::Permissions::CREATE_INVITE
                    | carbonis_protocol::Permissions::CONNECT
                    | carbonis_protocol::Permissions::SPEAK,
            ),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob cannot allow a permission he does not hold (Post Message).
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: junior.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Allow,
            }],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob CAN override the lower "Junior" role with a permission he holds
    // (Connect), and the owner can override any role.
    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: junior.id,
                permission: carbonis_protocol::Permissions::CONNECT,
                state: carbonis_protocol::OverrideState::Allow,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let resp = client
        .put(server.url(&overrides_path(srv.id, general.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetChannelOverridesRequest {
            overrides: vec![carbonis_protocol::ChannelOverride {
                role_id: boss.id,
                permission: carbonis_protocol::Permissions::POST_MESSAGE,
                state: carbonis_protocol::OverrideState::Deny,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// Upgrade path: a server that predates the roles table still gets @everyone
// ---------------------------------------------------------------------------

/// Build a database that looks like it was written by the binary *before*
/// ticket #2: schema version 1 only, one server with a member, and no `roles`
/// table at all.
async fn legacy_db(path: &str) -> (Uuid, Uuid, String) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{path}?mode=rwc"))
        .await
        .expect("connect legacy db");

    // Apply 0001 by hand and record it, so `open_db` later sees version 1 as
    // already applied and runs only 0002 and 0003. The bookkeeping table is
    // created the same way sqlx creates it.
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
    .expect("create migrations table");

    let migrator = sqlx::migrate!("./migrations");
    let v1 = migrator
        .iter()
        .find(|m| m.version == 20250101000001)
        .expect("migration 20250101000001");
    sqlx::raw_sql(v1.sql.as_ref())
        .execute(&pool)
        .await
        .expect("apply 0001");
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (?, ?, 1, ?, -1)",
    )
    .bind(v1.version)
    .bind(v1.description.as_ref())
    .bind(v1.checksum.as_ref())
    .execute(&pool)
    .await
    .expect("record 0001");

    let owner = Uuid::new_v4();
    let member = Uuid::new_v4();
    let server_id = Uuid::new_v4();
    let now = 1_700_000_000_000i64;
    for (id, email) in [(owner, "owner@example.com"), (member, "member@example.com")] {
        sqlx::query(
            "INSERT INTO users (id, email, username, password_hash, created_at)
             VALUES (?, ?, ?, 'not-a-real-hash', ?)",
        )
        .bind(id.to_string())
        .bind(email)
        .bind("legacy")
        .bind(now)
        .execute(&pool)
        .await
        .expect("insert user");
    }
    sqlx::query(
        "INSERT INTO servers (id, name, owner_id, created_at) VALUES (?, 'Old Server', ?, ?)",
    )
    .bind(server_id.to_string())
    .bind(owner.to_string())
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert server");
    sqlx::query(
        "INSERT INTO channels (id, server_id, name, kind, position, created_at)
         VALUES (?, ?, 'general', 'text', 0, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(server_id.to_string())
    .bind(now)
    .execute(&pool)
    .await
    .expect("insert channel");
    for id in [owner, member] {
        sqlx::query("INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)")
            .bind(server_id.to_string())
            .bind(id.to_string())
            .bind(now)
            .execute(&pool)
            .await
            .expect("insert member");
    }

    (owner, member, server_id.to_string())
}

#[tokio::test]
async fn migration_backfills_everyone_for_existing_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let path = db_path.to_str().unwrap();
    let (_owner, _legacy_member, server_id) = legacy_db(path).await;

    // Upgrading runs 0002 (creates the tables) and 0003 (backfills).
    let db = open_db(path).await.expect("open upgraded db");

    let roles: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT name, position, permissions, managed FROM roles WHERE server_id = ?",
    )
    .bind(server_id.clone())
    .fetch_all(&db)
    .await
    .expect("select roles");

    assert_eq!(
        roles.len(),
        1,
        "the legacy server must end up with exactly one role, got {roles:?}"
    );
    assert_eq!(roles[0].0, "@everyone");
    assert_eq!(roles[0].1, 0, "@everyone sits at position 0");
    // The backfill (0003) grants 31; the voice migration (0019) adds CONNECT
    // and SPEAK on top, so every member can drop into voice.
    assert_eq!(
        roles[0].2,
        31 | carbonis_protocol::Permissions::CONNECT.bits() as i64
            | carbonis_protocol::Permissions::SPEAK.bits() as i64,
        "@everyone holds the default permissions"
    );
    assert_eq!(roles[0].3, 1, "@everyone is managed");

    // Running the migration again changes nothing: the guard holds.
    let db2 = open_db(path).await.expect("re-open upgraded db");
    let again: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM roles WHERE server_id = ?")
        .bind(server_id.clone())
        .fetch_one(&db2)
        .await
        .expect("count roles");
    assert_eq!(again, 1, "the backfill must be idempotent");

    // And the API works for a member again: reading the server and listing its
    // roles are both allowed, which is what broke before the backfill.
    let server = TestServer::start(path).await;
    let alice = register(&server, "newcomer@example.com", "password123").await;
    sqlx::query("INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)")
        .bind(server_id.clone())
        .bind(alice.user.id.to_string())
        .bind(now_ms())
        .execute(&db)
        .await
        .expect("join legacy server");

    let resp = get_json(&server, &format!("/api/servers/{server_id}"), &alice.token)
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "a member must be able to read a server that predates the roles table"
    );
    let detail: ServerDetail = resp.json().await.unwrap();
    assert_eq!(detail.server.name, "Old Server");

    let resp = get_json(
        &server,
        &format!("/api/servers/{server_id}/roles"),
        &alice.token,
    )
    .await
    .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "a member must be able to list the roles of a server that predates the roles table"
    );
    let listed: Vec<carbonis_protocol::Role> = resp.json().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "@everyone");

    // Posting works too: the backfilled @everyone grants SEND_MESSAGES.
    let channel_id = detail.channels[0].id;
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "still works after the upgrade".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::CREATED,
        "a member must still be able to post after the upgrade"
    );

    server.stop().await;
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

// ---------------------------------------------------------------------------
// QA round 1: duplicate role names, and errors that say what went wrong
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_role_names_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;

    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Roles".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // The first "Mod" is fine.
    let url = server.url(&format!("/api/servers/{}/roles", srv.id));
    let create = |name: &str| {
        let client = client.clone();
        let url = url.clone();
        let token = alice.token.clone();
        let name = name.to_string();
        async move {
            client
                .post(&url)
                .bearer_auth(&token)
                .json(&carbonis_protocol::CreateRoleRequest {
                    name,
                    permissions: None,
                    position: None,
                })
                .send()
                .await
                .unwrap()
        }
    };

    let resp = create("Mod").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let first: carbonis_protocol::Role = resp.json().await.unwrap();

    // A second one with the same name is refused, with a message that says so.
    let resp = create("Mod").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(
        body.error.contains("already exists"),
        "unexpected error: {}",
        body.error
    );

    // A different case is the same name.
    let resp = create("mod").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Renaming a role onto another role's name is refused too.
    let resp = create("Admin").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let admin: carbonis_protocol::Role = resp.json().await.unwrap();

    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, first.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Admin".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Renaming it to something free works.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, first.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Moderator".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    // Keeping its own name is not a conflict.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, first.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Moderator".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let _: carbonis_protocol::Role = resp.json().await.unwrap();
    let _ = admin;

    // Two servers may each have a "Mod".
    let other: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Other".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", other.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Mod".into(),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    server.stop().await;
}

#[tokio::test]
async fn role_errors_explain_themselves() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;

    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Roles".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Bob joins and is given MANAGE_ROLES, but nothing else.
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

    let manager: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Manager".into(),
            permissions: Some(carbonis_protocol::Permissions::MANAGE_ROLES),
            position: Some(5),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![manager.id],
        })
        .send()
        .await
        .unwrap();

    // Bob now manages roles. Creating one with the default position puts it at
    // the top of the list, above him: the refusal must say why.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Too High".into(),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(
        body.error.contains("highest role"),
        "the error should explain the position rule, got: {}",
        body.error
    );

    // The same role at a position below Bob is fine.
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Helper".into(),
            permissions: None,
            position: Some(2),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let helper: carbonis_protocol::Role = resp.json().await.unwrap();

    // Granting a permission Bob does not hold is refused, and names it.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, helper.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: None,
            permissions: Some(carbonis_protocol::Permissions::BAN_MEMBERS),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(
        body.error.contains("Ban Members"),
        "the error should name the missing permission, got: {}",
        body.error
    );

    // Editing a role above Bob's highest role says which rule broke.
    let resp = client
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, manager.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::UpdateRoleRequest {
            name: Some("Renamed".into()),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(
        body.error.contains("Manager"),
        "the error should name the role, got: {}",
        body.error
    );

    // A member with no MANAGE_ROLES is told what they need.
    let carol = register(&server, "carol@example.com", "password123").await;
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
        .bearer_auth(&carol.token)
        .send()
        .await
        .unwrap();
    let resp = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&carol.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Nope".into(),
            permissions: None,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(
        body.error.contains("Manage Roles"),
        "the error should name the missing permission, got: {}",
        body.error
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-1 (ticket #3): replies quote the parent message
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reply_quotes_parent_message() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let client = reqwest::Client::new();

    // Alice creates a server; Bob joins.
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Replies".into(),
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

    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);

    // Alice posts the parent message.
    let parent: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "hello world".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(parent.reply_to.is_none());

    // Bob connects over the WebSocket before replying, so he sees the reply
    // arrive live with its quote.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(
        matches!(first, ServerEvent::Ready),
        "expected Ready, got {first:?}"
    );

    // Bob replies to it.
    let reply: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "hi alice".into(),
            reply_to: Some(parent.id),
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply.content, "hi alice");

    // The reply carries the parent's quote: id, author and excerpt.
    let quote = reply
        .reply_to
        .as_ref()
        .expect("reply must quote its parent");
    assert_eq!(quote.id, parent.id);
    assert_eq!(quote.author_name.as_deref(), Some("alice"));
    assert_eq!(quote.excerpt.as_deref(), Some("hello world"));

    // Bob receives the reply live (the hub also delivers to the sender), with
    // the quote intact.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("reply not delivered within 1s");
    match received {
        ServerEvent::MessageCreated {
            channel_id: cid,
            message,
            ..
        } => {
            assert_eq!(cid, channel_id);
            assert_eq!(message.id, reply.id);
            let quote = message
                .reply_to
                .as_ref()
                .expect("live reply must quote its parent");
            assert_eq!(quote.id, parent.id);
            assert_eq!(quote.author_name.as_deref(), Some("alice"));
            assert_eq!(quote.excerpt.as_deref(), Some("hello world"));
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    // History returns the reply with its quote too.
    let page: MessagesResponse = client
        .get(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 2);
    let from_history = page.messages.iter().find(|m| m.id == reply.id).unwrap();
    let quote = from_history
        .reply_to
        .as_ref()
        .expect("history reply must quote its parent");
    assert_eq!(quote.id, parent.id);
    assert_eq!(quote.author_name.as_deref(), Some("alice"));
    assert_eq!(quote.excerpt.as_deref(), Some("hello world"));

    server.stop().await;
}

#[tokio::test]
async fn reply_to_message_in_other_channel_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Replies".into(),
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
    let general = detail.channels[0].id;

    // A second channel.
    let other: carbonis_protocol::Channel = client
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateChannelRequest {
            name: "Dev".into(),
            kind: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // A message in #general.
    let parent: Message = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, general
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "in general".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Replying to it from #dev is refused: the parent is not in this channel.
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, other.id
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "cross-channel reply".into(),
            reply_to: Some(parent.id),
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // A reply to a message that never existed is refused too.
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, general
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "reply to nothing".into(),
            reply_to: Some(999_999),
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    server.stop().await;
}

#[tokio::test]
async fn reply_excerpt_is_truncated() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Replies".into(),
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

    // A parent message longer than the excerpt limit.
    let long = "x".repeat(250);
    let parent: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: long.clone(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let reply: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "short reply".into(),
            reply_to: Some(parent.id),
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // The quote holds at most 100 characters of the parent plus an ellipsis.
    let quote = reply
        .reply_to
        .as_ref()
        .expect("reply must quote its parent");
    let excerpt = quote.excerpt.as_deref().expect("excerpt must be present");
    assert!(
        excerpt.ends_with('…'),
        "excerpt should end with an ellipsis"
    );
    assert_eq!(excerpt.chars().count(), 101);
    assert!(long.starts_with(&excerpt[..excerpt.len() - "…".len()]));

    server.stop().await;
}

#[tokio::test]
async fn reply_survives_when_parent_is_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
    let server = TestServer::start(&db_path).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Replies".into(),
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

    let parent: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "delete me".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reply: Message = client
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "keep me".into(),
            reply_to: Some(parent.id),
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // The parent is deleted behind the server's back (there is no delete
    // endpoint yet); the reply must survive and say the parent is unavailable.
    let db = open_db(&db_path).await.unwrap();
    sqlx::query("DELETE FROM messages WHERE id = ?")
        .bind(parent.id)
        .execute(&db)
        .await
        .unwrap();

    let page: MessagesResponse = client
        .get(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    let survivor = &page.messages[0];
    assert_eq!(survivor.id, reply.id);
    let quote = survivor
        .reply_to
        .as_ref()
        .expect("reply must still quote its parent");
    assert_eq!(quote.id, parent.id);
    assert!(
        quote.author_name.is_none() && quote.excerpt.is_none(),
        "the quote must report the parent as unavailable, got {quote:?}"
    );

    server.stop().await;
}

#[tokio::test]
async fn reply_persists_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db_str = db_path.to_str().unwrap().to_string();

    // First run: post a parent and a reply.
    let parent_id;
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
        let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);
        let parent: Message = client
            .post(server.url(&messages_path))
            .bearer_auth(&alice.token)
            .json(&SendMessageRequest {
                content: "remember this".into(),
                reply_to: None,
                attachment_ids: Vec::new(),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        parent_id = parent.id;
        client
            .post(server.url(&messages_path))
            .bearer_auth(&alice.token)
            .json(&SendMessageRequest {
                content: "a reply that persists".into(),
                reply_to: Some(parent.id),
                attachment_ids: Vec::new(),
            })
            .send()
            .await
            .unwrap();
        server.stop().await;
    }

    // Second run against the same database: the reply and its quote survive.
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
        assert_eq!(page.messages.len(), 2);
        let reply = page
            .messages
            .iter()
            .find(|m| m.content == "a reply that persists")
            .unwrap();
        let quote = reply
            .reply_to
            .as_ref()
            .expect("reply must still quote its parent after restart");
        assert_eq!(quote.id, parent_id);
        assert_eq!(quote.author_name.as_deref(), Some("alice"));
        assert_eq!(quote.excerpt.as_deref(), Some("remember this"));
        server.stop().await;
    }
}

// ---------------------------------------------------------------------------
// FR-5: emoji reactions
// ---------------------------------------------------------------------------

/// Percent-encoded emoji for URL path segments (the client encodes them the
/// same way).
const THUMBS_UP: &str = "%F0%9F%91%8D"; // 👍
const PARTY: &str = "%F0%9F%8E%89"; // 🎉

/// Set up a server with Alice (owner), Bob (member) and one message from
/// Alice. Returns (server, alice, bob, server_id, channel_id, message_id).
async fn reaction_setup(server: &TestServer) -> (AuthResponse, AuthResponse, Uuid, Uuid, i64) {
    let client = reqwest::Client::new();
    let alice = register(server, "alice@example.com", "password123").await;
    let bob = register(server, "bob@example.com", "password123").await;
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "React".into(),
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
    let message: Message = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, channel_id
        )))
        .bearer_auth(&alice.token)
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
    (alice, bob, srv.id, channel_id, message.id)
}

fn reaction_path(server_id: Uuid, channel_id: Uuid, message_id: i64, emoji: &str) -> String {
    format!(
        "/api/servers/{}/channels/{}/messages/{}/reactions/{}",
        server_id, channel_id, message_id, emoji
    )
}

#[tokio::test]
async fn reaction_add_remove_and_duplicate_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, server_id, channel_id, message_id) = reaction_setup(&server).await;
    let client = reqwest::Client::new();
    let path = reaction_path(server_id, channel_id, message_id, THUMBS_UP);

    // Alice adds 👍.
    let resp = client
        .put(server.url(&path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "add reaction failed");

    // Bob adds 👍 and 🎉.
    let resp = client
        .put(server.url(&path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let resp = client
        .put(server.url(&reaction_path(server_id, channel_id, message_id, PARTY)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // The history shows both reactions with their counts and reactors.
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            server_id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let message = page.messages.iter().find(|m| m.id == message_id).unwrap();
    let thumbs = message
        .reactions
        .iter()
        .find(|r| r.emoji == "👍")
        .expect("👍 reaction missing");
    assert_eq!(thumbs.count, 2);
    assert!(thumbs.user_ids.contains(&alice.user.id));
    assert!(thumbs.user_ids.contains(&bob.user.id));
    let party = message
        .reactions
        .iter()
        .find(|r| r.emoji == "🎉")
        .expect("🎉 reaction missing");
    assert_eq!(party.count, 1);
    assert_eq!(party.user_ids, vec![bob.user.id]);

    // A user cannot add the same emoji twice to one message.
    let resp = client
        .put(server.url(&path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Alice removes her 👍 by clicking it again (DELETE).
    let resp = client
        .delete(server.url(&path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Removing a reaction that is not there is a 404.
    let resp = client
        .delete(server.url(&path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // The count dropped to Bob's single 👍; 🎉 is untouched.
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            server_id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let message = page.messages.iter().find(|m| m.id == message_id).unwrap();
    let thumbs = message
        .reactions
        .iter()
        .find(|r| r.emoji == "👍")
        .expect("👍 reaction missing");
    assert_eq!(thumbs.count, 1);
    assert_eq!(thumbs.user_ids, vec![bob.user.id]);
    assert_eq!(
        message
            .reactions
            .iter()
            .find(|r| r.emoji == "🎉")
            .unwrap()
            .count,
        1
    );

    server.stop().await;
}

#[tokio::test]
async fn reaction_updates_are_delivered_live() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, server_id, channel_id, message_id) = reaction_setup(&server).await;
    let client = reqwest::Client::new();

    // Bob watches the channel over the WebSocket.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready));

    // Alice adds 👍; Bob sees the count change live.
    client
        .put(server.url(&reaction_path(server_id, channel_id, message_id, THUMBS_UP)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("reaction not delivered within 1s");
    match event {
        ServerEvent::MessageReactionsUpdated {
            channel_id: cid,
            message_id: mid,
            reactions,
            ..
        } => {
            assert_eq!(cid, channel_id);
            assert_eq!(mid, message_id);
            assert_eq!(reactions.len(), 1);
            assert_eq!(reactions[0].emoji, "👍");
            assert_eq!(reactions[0].count, 1);
            assert_eq!(reactions[0].user_ids, vec![alice.user.id]);
        }
        other => panic!("expected MessageReactionsUpdated, got {other:?}"),
    }

    // Alice removes it; Bob sees the reaction list empty again.
    client
        .delete(server.url(&reaction_path(server_id, channel_id, message_id, THUMBS_UP)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("removal not delivered within 1s");
    match event {
        ServerEvent::MessageReactionsUpdated { reactions, .. } => {
            assert!(
                reactions.is_empty(),
                "expected empty reactions, got {reactions:?}"
            );
        }
        other => panic!("expected MessageReactionsUpdated, got {other:?}"),
    }

    server.stop().await;
}

#[tokio::test]
async fn reaction_persists_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db_str = db_path.to_str().unwrap().to_string();

    // First run: post a message and react to it.
    let message_id;
    let server_id;
    let channel_id;
    {
        let server = TestServer::start(&db_str).await;
        let (alice, _bob, sid, cid, mid) = reaction_setup(&server).await;
        server_id = sid;
        channel_id = cid;
        message_id = mid;
        client_put_reaction(
            &server,
            &alice.token,
            &reaction_path(sid, cid, mid, THUMBS_UP),
        )
        .await;
        server.stop().await;
    }

    // Second run against the same database: the reaction is still there.
    {
        let server = TestServer::start(&db_str).await;
        let alice = login(&server, "alice@example.com", "password123").await;
        let client = reqwest::Client::new();
        let page: MessagesResponse = client
            .get(server.url(&format!(
                "/api/servers/{}/channels/{}/messages",
                server_id, channel_id
            )))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let message = page.messages.iter().find(|m| m.id == message_id).unwrap();
        assert_eq!(message.reactions.len(), 1);
        assert_eq!(message.reactions[0].emoji, "👍");
        assert_eq!(message.reactions[0].count, 1);
        assert_eq!(message.reactions[0].user_ids, vec![alice.user.id]);
        server.stop().await;
    }
}

async fn client_put_reaction(server: &TestServer, token: &str, path: &str) {
    let resp = reqwest::Client::new()
        .put(server.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "add reaction failed");
}

#[tokio::test]
async fn non_member_cannot_react() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, _bob, server_id, channel_id, message_id) = reaction_setup(&server).await;
    let mallory = register(&server, "mallory@example.com", "password123").await;
    let client = reqwest::Client::new();
    let path = reaction_path(server_id, channel_id, message_id, THUMBS_UP);

    // Mallory is not a member: adding a reaction is forbidden.
    let resp = client
        .put(server.url(&path))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Removing is forbidden too.
    let resp = client
        .delete(server.url(&path))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401, not 403.
    let resp = client.put(server.url(&path)).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let resp = client.delete(server.url(&path)).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // And the reaction was never stored: Alice sees no reactions.
    let page: MessagesResponse = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            server_id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let message = page.messages.iter().find(|m| m.id == message_id).unwrap();
    assert!(message.reactions.is_empty());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// renaming a server
// ---------------------------------------------------------------------------

#[tokio::test]
async fn renaming_a_server_needs_manage_server_and_reaches_members_live() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let server = TestServer::start(db_path.to_str().unwrap()).await;
    let (alice, bob, srv, _) = hidden_channel_setup(&server).await;
    let mut ws = connect(&server, &bob.token).await;

    let rename = |token: String, name: String| {
        let url = server.url(&format!("/api/servers/{}", srv.id));
        async move {
            reqwest::Client::new()
                .patch(url)
                .bearer_auth(token)
                .json(&serde_json::json!({ "name": name }))
                .send()
                .await
                .unwrap()
        }
    };

    // A plain member is refused, and so are unusable names.
    let refused = rename(bob.token.clone(), "Bob's".into()).await;
    assert_eq!(refused.status(), 403);
    for bad in ["   ".to_owned(), "x".repeat(65)] {
        let refused = rename(alice.token.clone(), bad).await;
        assert_eq!(refused.status(), 400);
    }
    assert!(drain(&mut ws).await.is_empty());

    // The owner renames it: the name is trimmed, and nothing else changes.
    let renamed = rename(alice.token.clone(), "  New name ".into()).await;
    assert_eq!(renamed.status(), 200);
    let renamed: Server = renamed.json().await.unwrap();
    assert_eq!(renamed.name, "New name");
    assert_eq!(renamed.owner_id, srv.owner_id);

    // Bob hears about it live, and it is stored.
    let events = drain(&mut ws).await;
    assert!(
        matches!(&events[..], [ServerEvent::ServerUpdated { server_id, server }]
            if *server_id == srv.id && server.name == "New name"),
        "got {events:?}"
    );
    let detail: ServerDetail = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.server.name, "New name");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: live events respect View Channel (ticket #39)
// ---------------------------------------------------------------------------

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(server: &TestServer, token: &str) -> Socket {
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(Some(token)))
        .await
        .expect("ws");
    assert!(matches!(next_event(&mut ws).await, ServerEvent::Ready));
    ws
}

/// Every event already on its way to the socket.
async fn drain(ws: &mut Socket) -> Vec<ServerEvent> {
    let mut events = Vec::new();
    while let Ok(event) =
        tokio::time::timeout(std::time::Duration::from_millis(300), next_event(ws)).await
    {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn live_events_follow_view_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, server_id, channel_id, message_id) = reaction_setup(&server).await;
    let client = reqwest::Client::new();
    let mut alice_ws = connect(&server, &alice.token).await;
    let mut bob_ws = connect(&server, &bob.token).await;

    let roles: Vec<carbonis_protocol::Role> = client
        .get(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let everyone = roles.iter().find(|r| r.managed).expect("@everyone").clone();

    // Visible, hidden, visible again, all on the same sockets.
    for (round, can_view) in [true, false, true].into_iter().enumerate() {
        let mut permissions = everyone.permissions;
        if !can_view {
            permissions.0 &= !carbonis_protocol::Permissions::VIEW_CHANNEL.0;
        }
        let resp = client
            .patch(server.url(&format!("/api/servers/{server_id}/roles/{}", everyone.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::UpdateRoleRequest {
                name: None,
                permissions: Some(permissions),
                position: None,
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());

        let resp = client
            .post(server.url(&format!("/api/servers/{server_id}/channels")))
            .bearer_auth(&alice.token)
            .json(&CreateChannelRequest {
                name: format!("round-{round}"),
                kind: Default::default(),
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
        let resp = client
            .post(server.url(&format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages"
            )))
            .bearer_auth(&alice.token)
            .json(&SendMessageRequest {
                content: format!("round {round}"),
                reply_to: None,
                attachment_ids: Vec::new(),
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
        let path = reaction_path(server_id, channel_id, message_id, &format!("r{round}"));
        client_put_reaction(&server, &alice.token, &path).await;

        for (ws, sees) in [(&mut alice_ws, true), (&mut bob_ws, can_view)] {
            let events = drain(ws).await;
            // Role events reach everyone, so clients stay up to date.
            assert!(events
                .iter()
                .any(|e| matches!(e, ServerEvent::RoleUpdated { .. })));
            let channel_events = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        ServerEvent::ChannelCreated { .. }
                            | ServerEvent::MessageCreated { .. }
                            | ServerEvent::MessageReactionsUpdated { .. }
                    )
                })
                .count();
            assert_eq!(
                channel_events,
                if sees { 3 } else { 0 },
                "round {round}: {events:?}"
            );
        }
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-2: View Channel overrides hide channels (ticket #44)
// ---------------------------------------------------------------------------

/// Set the whole override set of a channel (PUT replaces it).
async fn set_overrides(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    overrides: Vec<carbonis_protocol::ChannelOverride>,
) {
    let resp = reqwest::Client::new()
        .put(server.url(&overrides_path(server_id, channel_id)))
        .bearer_auth(token)
        .json(&carbonis_protocol::SetChannelOverridesRequest { overrides })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "set overrides failed");
}

fn override_for(
    role_id: Uuid,
    permission: carbonis_protocol::Permissions,
    state: carbonis_protocol::OverrideState,
) -> carbonis_protocol::ChannelOverride {
    carbonis_protocol::ChannelOverride {
        role_id,
        permission,
        state,
    }
}

/// A server with a "staff" channel, Bob as a member and Alice as the owner.
async fn hidden_channel_setup(server: &TestServer) -> (AuthResponse, AuthResponse, Server, Uuid) {
    let client = reqwest::Client::new();
    let alice = register(server, "alice@example.com", "password123").await;
    let bob = register(server, "bob@example.com", "password123").await;
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Hidden".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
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
    let channel: carbonis_protocol::Channel = client
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateChannelRequest {
            name: "staff".into(),
            kind: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (alice, bob, srv, channel.id)
}

async fn server_channels(server: &TestServer, token: &str, server_id: Uuid) -> Vec<Uuid> {
    let detail: ServerDetail = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    detail.channels.iter().map(|c| c.id).collect()
}

#[tokio::test]
async fn view_channel_override_hides_channel_and_blocks_access() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, srv, staff_id) = hidden_channel_setup(&server).await;
    let client = reqwest::Client::new();

    let detail: ServerDetail = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();

    // Alice posts a message in #staff so there is something to react to.
    let message: Message = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "staff only".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Baseline: Bob sees #staff.
    assert!(server_channels(&server, &bob.token, srv.id)
        .await
        .contains(&staff_id));

    // The owner denies View Channel for @everyone on #staff.
    set_overrides(
        &server,
        &alice.token,
        srv.id,
        staff_id,
        vec![override_for(
            everyone.id,
            carbonis_protocol::Permissions::VIEW_CHANNEL,
            carbonis_protocol::OverrideState::Deny,
        )],
    )
    .await;

    // The channel disappears from Bob's list without him reconnecting or
    // signing in again (the same token keeps working).
    assert!(!server_channels(&server, &bob.token, srv.id)
        .await
        .contains(&staff_id));
    // The owner still sees every channel.
    assert!(server_channels(&server, &alice.token, srv.id)
        .await
        .contains(&staff_id));

    // Reading, posting and reacting are all refused.
    let resp = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "sneak".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = client
        .put(server.url(&reaction_path(srv.id, staff_id, message.id, THUMBS_UP)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Allowing View Channel again brings the channel back, live.
    set_overrides(
        &server,
        &alice.token,
        srv.id,
        staff_id,
        vec![override_for(
            everyone.id,
            carbonis_protocol::Permissions::VIEW_CHANNEL,
            carbonis_protocol::OverrideState::Allow,
        )],
    )
    .await;
    assert!(server_channels(&server, &bob.token, srv.id)
        .await
        .contains(&staff_id));
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "back".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

#[tokio::test]
async fn view_channel_override_precedence_everyone_deny_role_allow() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, srv, staff_id) = hidden_channel_setup(&server).await;
    let client = reqwest::Client::new();
    let carol = register(&server, "carol@example.com", "password123").await;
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
        .bearer_auth(&carol.token)
        .send()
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
    let everyone = detail.roles.iter().find(|r| r.name == "@everyone").unwrap();
    let moderators: carbonis_protocol::Role = client
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateRoleRequest {
            name: "Moderators".into(),
            permissions: None,
            position: Some(5),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Bob is a Moderator, Carol is not.
    let resp = client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SetMemberRolesRequest {
            role_ids: vec![moderators.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Deny View Channel to @everyone, allow it to Moderators: the allow wins
    // for the Moderators, everyone else loses the channel.
    set_overrides(
        &server,
        &alice.token,
        srv.id,
        staff_id,
        vec![
            override_for(
                everyone.id,
                carbonis_protocol::Permissions::VIEW_CHANNEL,
                carbonis_protocol::OverrideState::Deny,
            ),
            override_for(
                moderators.id,
                carbonis_protocol::Permissions::VIEW_CHANNEL,
                carbonis_protocol::OverrideState::Allow,
            ),
        ],
    )
    .await;

    assert!(server_channels(&server, &bob.token, srv.id)
        .await
        .contains(&staff_id));
    assert!(!server_channels(&server, &carol.token, srv.id)
        .await
        .contains(&staff_id));
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&bob.token)
        .json(&SendMessageRequest {
            content: "mod post".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, staff_id
        )))
        .bearer_auth(&carol.token)
        .json(&SendMessageRequest {
            content: "nope".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The other way round: allow @everyone, deny Moderators. A role's deny
    // beats the @everyone allow, so Bob loses the channel and Carol keeps it.
    set_overrides(
        &server,
        &alice.token,
        srv.id,
        staff_id,
        vec![
            override_for(
                everyone.id,
                carbonis_protocol::Permissions::VIEW_CHANNEL,
                carbonis_protocol::OverrideState::Allow,
            ),
            override_for(
                moderators.id,
                carbonis_protocol::Permissions::VIEW_CHANNEL,
                carbonis_protocol::OverrideState::Deny,
            ),
        ],
    )
    .await;
    assert!(!server_channels(&server, &bob.token, srv.id)
        .await
        .contains(&staff_id));
    assert!(server_channels(&server, &carol.token, srv.id)
        .await
        .contains(&staff_id));

    server.stop().await;
}

#[tokio::test]
async fn live_events_follow_channel_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, server_id, channel_id, message_id) = reaction_setup(&server).await;
    let client = reqwest::Client::new();
    let mut bob_ws = connect(&server, &bob.token).await;

    let roles: Vec<carbonis_protocol::Role> = client
        .get(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let everyone = roles.iter().find(|r| r.managed).expect("@everyone").clone();

    // Deny View Channel for @everyone on the channel.
    set_overrides(
        &server,
        &alice.token,
        server_id,
        channel_id,
        vec![override_for(
            everyone.id,
            carbonis_protocol::Permissions::VIEW_CHANNEL,
            carbonis_protocol::OverrideState::Deny,
        )],
    )
    .await;

    // Bob gets the override event (role events reach everyone) but no channel
    // content: a new message and a reaction must not arrive.
    let events = drain(&mut bob_ws).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, ServerEvent::ChannelOverridesUpdated { .. })));
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "hidden".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let path = reaction_path(server_id, channel_id, message_id, THUMBS_UP);
    client_put_reaction(&server, &alice.token, &path).await;
    let events = drain(&mut bob_ws).await;
    assert!(
        !events.iter().any(|e| {
            matches!(
                e,
                ServerEvent::MessageCreated { .. } | ServerEvent::MessageReactionsUpdated { .. }
            )
        }),
        "hidden channel content leaked: {events:?}"
    );

    // Allowing View Channel again brings the events back, on the same socket.
    set_overrides(
        &server,
        &alice.token,
        server_id,
        channel_id,
        vec![override_for(
            everyone.id,
            carbonis_protocol::Permissions::VIEW_CHANNEL,
            carbonis_protocol::OverrideState::Allow,
        )],
    )
    .await;
    let events = drain(&mut bob_ws).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, ServerEvent::ChannelOverridesUpdated { .. })));
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "visible again".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let events = drain(&mut bob_ws).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, ServerEvent::MessageCreated { .. })));

    server.stop().await;
}

// Keep the unused-import warning away for types used only in some tests.
#[allow(dead_code)]
fn _types(_: Uuid, _: ErrorBody) {}
