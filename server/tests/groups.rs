//! End-to-end tests for group chats (ticket #22): creating a group with
//! several users, live delivery to all members, adding members, leaving, and
//! the security guarantees (NFR-2) for non-members.

use std::sync::Arc;

use carbonis_protocol::{
    AddConversationMemberRequest, AuthResponse, Conversation, ConversationMember,
    ConversationMessage, ConversationMessagesResponse, CreateGroupRequest, Invite, RegisterRequest,
    Server, ServerEvent,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/dms.rs)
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

/// Alice creates a server; Bob and Carol join it, so all three share one.
async fn shared_server(server: &TestServer, alice: &AuthResponse) -> Uuid {
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::CreateServerRequest {
            name: "Groups".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    srv.id
}

async fn join_via_invite(
    server: &TestServer,
    alice: &AuthResponse,
    guest: &AuthResponse,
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
        .bearer_auth(&guest.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "join failed: {}", resp.status());
}

async fn create_group(
    server: &TestServer,
    from: &AuthResponse,
    name: Option<&str>,
    user_ids: Vec<Uuid>,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url("/api/conversations/group"))
        .bearer_auth(&from.token)
        .json(&CreateGroupRequest {
            name: name.map(str::to_string),
            user_ids,
        })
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
// FR-4: a group with two or more others, all members see messages live
// ---------------------------------------------------------------------------

#[tokio::test]
async fn group_creation_and_live_delivery_to_all_members() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;
    join_via_invite(&server, &alice, &carol, srv_id).await;

    // Alice creates a group with Bob and Carol.
    let resp = create_group(
        &server,
        &alice,
        Some("game night"),
        vec![bob.user.id, carol.user.id],
    )
    .await;
    assert!(
        resp.status().is_success(),
        "group failed: {}",
        resp.status()
    );
    let group: Conversation = resp.json().await.unwrap();
    assert_eq!(group.kind, "group");
    assert_eq!(group.name.as_deref(), Some("game night"));
    assert!(group.recipient.is_none());

    // All three see the group in their conversation list.
    let client = reqwest::Client::new();
    for user in [&alice, &bob, &carol] {
        let list: Vec<Conversation> = client
            .get(server.url("/api/conversations"))
            .bearer_auth(&user.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, group.id);
        assert_eq!(list[0].kind, "group");
        assert_eq!(list[0].name.as_deref(), Some("game night"));
    }

    // All three connect over the WebSocket.
    let (mut ws_alice, _) = tokio_tungstenite::connect_async(server.ws_url(&alice.token))
        .await
        .expect("alice ws");
    let (mut ws_bob, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    let (mut ws_carol, _) = tokio_tungstenite::connect_async(server.ws_url(&carol.token))
        .await
        .expect("carol ws");
    assert!(matches!(
        next_event(&mut ws_alice).await,
        ServerEvent::Ready
    ));
    assert!(matches!(next_event(&mut ws_bob).await, ServerEvent::Ready));
    assert!(matches!(
        next_event(&mut ws_carol).await,
        ServerEvent::Ready
    ));

    // Alice posts; Bob and Carol receive it live within the 1s budget.
    let posted: ConversationMessage = client
        .post(server.url(&format!("/api/conversations/{}/messages", group.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "hello group".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted.content, "hello group");
    assert_eq!(posted.sender_id, alice.user.id);

    for (name, ws) in [("bob", &mut ws_bob), ("carol", &mut ws_carol)] {
        let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(ws))
            .await
            .unwrap_or_else(|_| panic!("{name} did not receive the message within 1s"));
        match received {
            ServerEvent::DmMessageCreated {
                conversation_id,
                message,
            } => {
                assert_eq!(conversation_id, group.id);
                assert_eq!(message.id, posted.id);
                assert_eq!(message.content, "hello group");
            }
            other => panic!("expected DmMessageCreated, got {other:?}"),
        }
    }

    // Every member can read the history with GET.
    for user in [&alice, &bob, &carol] {
        let page: ConversationMessagesResponse = client
            .get(server.url(&format!("/api/conversations/{}/messages", group.id)))
            .bearer_auth(&user.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].content, "hello group");
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-4: a member adds another user, who appears in the member list and posts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_can_add_another_user() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let dave = register(&server, "dave@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;
    join_via_invite(&server, &alice, &carol, srv_id).await;
    join_via_invite(&server, &alice, &dave, srv_id).await;

    let group: Conversation = create_group(&server, &alice, None, vec![bob.user.id, carol.user.id])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        group.name.as_deref(),
        Some("Group"),
        "name defaults to Group"
    );

    let client = reqwest::Client::new();

    // Bob adds Dave to the group.
    let added: ConversationMember = client
        .post(server.url(&format!("/api/conversations/{}/members", group.id)))
        .bearer_auth(&bob.token)
        .json(&AddConversationMemberRequest {
            user_id: dave.user.id,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(added.user_id, dave.user.id);
    assert_eq!(added.username, "dave");

    // Dave appears in the member list.
    let members: Vec<ConversationMember> = client
        .get(server.url(&format!("/api/conversations/{}/members", group.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<Uuid> = members.iter().map(|m| m.user_id).collect();
    assert!(ids.contains(&alice.user.id));
    assert!(ids.contains(&bob.user.id));
    assert!(ids.contains(&carol.user.id));
    assert!(ids.contains(&dave.user.id));

    // Dave sees the group in his conversation list and can post.
    let list: Vec<Conversation> = client
        .get(server.url("/api/conversations"))
        .bearer_auth(&dave.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, group.id);

    let posted: ConversationMessage = client
        .post(server.url(&format!("/api/conversations/{}/messages", group.id)))
        .bearer_auth(&dave.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "hi from dave".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(posted.sender_id, dave.user.id);

    // Adding an existing member again is a no-op, not an error.
    let resp = client
        .post(server.url(&format!("/api/conversations/{}/members", group.id)))
        .bearer_auth(&bob.token)
        .json(&AddConversationMemberRequest {
            user_id: dave.user.id,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// FR-4: a member who leaves no longer receives or can read the messages
// ---------------------------------------------------------------------------

#[tokio::test]
async fn leaving_stops_delivery_and_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;
    join_via_invite(&server, &alice, &carol, srv_id).await;

    let group: Conversation = create_group(&server, &alice, None, vec![bob.user.id, carol.user.id])
        .await
        .json()
        .await
        .unwrap();

    let client = reqwest::Client::new();

    // Bob connects over the WebSocket, then leaves the group.
    let (mut ws_bob, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    assert!(matches!(next_event(&mut ws_bob).await, ServerEvent::Ready));

    let resp = client
        .delete(server.url(&format!("/api/conversations/{}/members/me", group.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "leave failed: {}",
        resp.status()
    );

    // Bob is no longer in the member list.
    let members: Vec<ConversationMember> = client
        .get(server.url(&format!("/api/conversations/{}/members", group.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!members.iter().any(|m| m.user_id == bob.user.id));

    // The group is gone from Bob's conversation list.
    let list: Vec<Conversation> = client
        .get(server.url("/api/conversations"))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.is_empty());

    // Carol connects over the WebSocket before the post, so she can receive
    // it live.
    let (mut ws_carol, _) = tokio_tungstenite::connect_async(server.ws_url(&carol.token))
        .await
        .expect("carol ws");
    assert!(matches!(
        next_event(&mut ws_carol).await,
        ServerEvent::Ready
    ));

    // Alice posts: Bob must not receive it on his open socket.
    let posted: ConversationMessage = client
        .post(server.url(&format!("/api/conversations/{}/messages", group.id)))
        .bearer_auth(&alice.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "after bob left".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Carol receives it; Bob's socket gets nothing for this message.
    let received =
        tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws_carol))
            .await
            .expect("carol did not receive the message within 1s");
    match received {
        ServerEvent::DmMessageCreated { message, .. } => {
            assert_eq!(message.id, posted.id);
        }
        other => panic!("expected DmMessageCreated, got {other:?}"),
    }
    // Give Bob's socket a moment, then assert nothing arrived for the group.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(300), ws_bob.next())
        .await
        .expect_err("bob received a message after leaving");

    // Bob can no longer read the history or post.
    let resp = client
        .get(server.url(&format!("/api/conversations/{}/messages", group.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = client
        .post(server.url(&format!("/api/conversations/{}/messages", group.id)))
        .bearer_auth(&bob.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "sneak".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// NFR-2: a non-member cannot read the group by direct API call
// ---------------------------------------------------------------------------

#[tokio::test]
async fn non_member_cannot_read_the_group() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let eve = register(&server, "eve@example.com", "password123").await;
    let srv_id = shared_server(&server, &alice).await;
    join_via_invite(&server, &alice, &bob, srv_id).await;
    join_via_invite(&server, &alice, &carol, srv_id).await;
    join_via_invite(&server, &alice, &eve, srv_id).await;

    let group: Conversation = create_group(&server, &alice, None, vec![bob.user.id, carol.user.id])
        .await
        .json()
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let path = format!("/api/conversations/{}/messages", group.id);

    // Eve shares a server but is not a member: refused.
    let resp = client
        .get(server.url(&path))
        .bearer_auth(&eve.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let resp = client
        .post(server.url(&path))
        .bearer_auth(&eve.token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: "peek".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The member list is members-only too.
    let resp = client
        .get(server.url(&format!("/api/conversations/{}/members", group.id)))
        .bearer_auth(&eve.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401.
    let resp = client.get(server.url(&path)).send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // A group needs at least two other users.
    let resp = create_group(&server, &alice, None, vec![bob.user.id]).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let resp = create_group(&server, &alice, None, vec![alice.user.id, bob.user.id]).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // A user with no shared server cannot be invited.
    let mallory = register(&server, "mallory@example.com", "password123").await;
    let resp = create_group(&server, &alice, None, vec![bob.user.id, mallory.user.id]).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}
