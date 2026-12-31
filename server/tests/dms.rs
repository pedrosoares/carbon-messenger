//! End-to-end tests for direct messages (ticket #5): starting a DM, reusing
//! the conversation, live delivery over the WebSocket, persistence across a
//! restart, and the security guarantees (NFR-2) for non-participants.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Conversation, ConversationMessage, ConversationMessagesResponse, Invite,
    LoginRequest, RegisterRequest, Server, ServerEvent, StartDmRequest,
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

    fn ws_url(&self, token: &str) -> String {
        let base = self.base_url.replacen("http://", "ws://", 1);
        format!("{base}/api/ws?token={token}")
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

/// Alice creates a server and Bob joins it, so the two share a server.
async fn shared_server(server: &TestServer, alice: &AuthResponse) -> Uuid {
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateServerRequest { name: "DMs".into() })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    srv.id
}

/// Bob joins Alice's server with an invite code.
async fn join_via_invite(
    server: &TestServer,
    alice: &AuthResponse,
    bob: &AuthResponse,
    srv_id: Uuid,
) {
    let client = reqwest::Client::new();
    let invite: Invite = client
        .post(server.url(&format!("/api/servers/{}/invites", srv_id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "join failed: {}", resp.status());
}

async fn start_dm(server: &TestServer, from: &AuthResponse, to: Uuid) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url("/api/conversations/dm"))
        .bearer_auth(&from.token)
        .json(&StartDmRequest { user_id: to })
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

// ---------------------------------------------------------------------------
// FR-4: starting a DM, and reusing the conversation from both sides
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dm_creation_and_id_reuse() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;

    // Alice starts a DM with Bob.
    let resp = start_dm(&server, &alice, bob.user.id).await;
    assert!(resp.status().is_success(), "dm failed: {}", resp.status());
    let dm: Conversation = resp.json().await.unwrap();
    assert_eq!(dm.kind, "dm");
    assert_eq!(dm.recipient.as_ref().unwrap().id, bob.user.id);

    // Bob starts a DM with Alice: the same conversation comes back.
    let resp = start_dm(&server, &bob, alice.user.id).await;
    assert!(resp.status().is_success());
    let dm2: Conversation = resp.json().await.unwrap();
    assert_eq!(dm2.id, dm.id, "reopening a DM must reuse the conversation");

    // Both see the conversation in their list, with the other as recipient.
    let client = reqwest::Client::new();
    let list: Vec<Conversation> = client
        .get(server.url("/api/conversations"))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, dm.id);
    assert_eq!(list[0].recipient.as_ref().unwrap().id, bob.user.id);

    let list: Vec<Conversation> = client
        .get(server.url("/api/conversations"))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, dm.id);
    assert_eq!(list[0].recipient.as_ref().unwrap().id, alice.user.id);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: a user with no shared server is refused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dm_without_shared_server_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;

    // Alice and Bob share a server: allowed.
    let resp = start_dm(&server, &alice, bob.user.id).await;
    assert!(resp.status().is_success());

    // Carol shares no server with Alice: refused.
    let resp = start_dm(&server, &alice, carol.user.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // And the other way around.
    let resp = start_dm(&server, &carol, alice.user.id).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401.
    let resp = reqwest::Client::new()
        .post(server.url("/api/conversations/dm"))
        .json(&StartDmRequest {
            user_id: bob.user.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-4 + NFR-1: a message is pushed live to both participants, and the other
// can read it with GET
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dm_message_is_pushed_to_both_and_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;

    let dm: Conversation = start_dm(&server, &alice, bob.user.id)
        .await
        .json()
        .await
        .unwrap();

    // Both participants connect over the WebSocket.
    let (mut ws_alice, _) = tokio_tungstenite::connect_async(server.ws_url(&alice.token))
        .await
        .expect("alice ws");
    let (mut ws_bob, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    assert!(matches!(
        next_event(&mut ws_alice).await,
        ServerEvent::Ready
    ));
    assert!(matches!(next_event(&mut ws_bob).await, ServerEvent::Ready));

    // Alice posts a message.
    let client = reqwest::Client::new();
    let posted: ConversationMessage = client
        .post(server.url(&format!("/api/conversations/{}/messages", dm.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "hey bob".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted.content, "hey bob");
    assert_eq!(posted.sender_id, alice.user.id);

    // Bob receives it live, well within the 1s budget.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws_bob))
        .await
        .expect("message not delivered within 1s");
    match received {
        ServerEvent::DmMessageCreated {
            conversation_id,
            message,
        } => {
            assert_eq!(conversation_id, dm.id);
            assert_eq!(message.content, "hey bob");
            assert_eq!(message.sender_id, alice.user.id);
        }
        other => panic!("expected DmMessageCreated, got {other:?}"),
    }

    // Alice receives it on her own socket too.
    let received =
        tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws_alice))
            .await
            .expect("sender's own socket not notified within 1s");
    match received {
        ServerEvent::DmMessageCreated {
            conversation_id,
            message,
        } => {
            assert_eq!(conversation_id, dm.id);
            assert_eq!(message.id, posted.id);
        }
        other => panic!("expected DmMessageCreated, got {other:?}"),
    }

    // Bob reads the history with GET.
    let page: ConversationMessagesResponse = client
        .get(server.url(&format!("/api/conversations/{}/messages", dm.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].content, "hey bob");
    assert_eq!(page.messages[0].sender_name, "alice");

    server.stop().await;
}

// ---------------------------------------------------------------------------
// persistence: the conversation and its messages survive a server restart
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dm_persists_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db_str = db_path.to_str().unwrap().to_string();

    // First run: register, share a server, start a DM, post a message.
    let dm_id;
    {
        let server = TestServer::start(&db_str).await;
        let alice = register(&server, "alice@example.com", "password123").await;
        let bob = register(&server, "bob@example.com", "password123").await;
        let srv_id = shared_server(&server, &alice).await;
        join_via_invite(&server, &alice, &bob, srv_id).await;

        let dm: Conversation = start_dm(&server, &alice, bob.user.id)
            .await
            .json()
            .await
            .unwrap();
        dm_id = dm.id;
        reqwest::Client::new()
            .post(server.url(&format!("/api/conversations/{}/messages", dm.id)))
            .bearer_auth(&alice.token)
            .json(&carbonis_protocol::SendMessageRequest {
                content: "remember me".into(),
                reply_to: None,
                attachment_ids: Vec::new(),
            })
            .send()
            .await
            .unwrap();
        server.stop().await;
    }

    // Second run against the same database: everything is still there.
    {
        let server = TestServer::start(&db_str).await;
        let alice = login(&server, "alice@example.com", "password123").await;
        let bob = login(&server, "bob@example.com", "password123").await;
        let client = reqwest::Client::new();

        let list: Vec<Conversation> = client
            .get(server.url("/api/conversations"))
            .bearer_auth(&bob.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, dm_id);
        assert_eq!(list[0].recipient.as_ref().unwrap().id, alice.user.id);

        let page: ConversationMessagesResponse = client
            .get(server.url(&format!("/api/conversations/{}/messages", dm_id)))
            .bearer_auth(&bob.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].content, "remember me");

        // Reopening the DM still reuses the same conversation.
        let dm: Conversation = start_dm(&server, &bob, alice.user.id)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(dm.id, dm_id);

        server.stop().await;
    }
}

// ---------------------------------------------------------------------------
// NFR-2: a third user gets 403 and does not see the conversation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn third_user_is_refused_and_cannot_see_the_conversation() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let mallory = register(&server, "mallory@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;

    let dm: Conversation = start_dm(&server, &alice, bob.user.id)
        .await
        .json()
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let messages_path = format!("/api/conversations/{}/messages", dm.id);

    // Mallory is not a participant: reading is forbidden.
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
        .json(&carbonis_protocol::SendMessageRequest {
            content: "pwned".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The conversation does not show up in her list.
    let list: Vec<Conversation> = client
        .get(server.url("/api/conversations"))
        .bearer_auth(&mallory.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.is_empty(), "third user must not see the conversation");

    // Unauthenticated callers get 401, not 403.
    let resp = client.get(server.url(&messages_path)).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}
