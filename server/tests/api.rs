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
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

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
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let server = TestServer::start(tmp.path().to_str().unwrap()).await;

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

// Keep the unused-import warning away for types used only in some tests.
#[allow(dead_code)]
fn _types(_: Uuid, _: ErrorBody) {}
