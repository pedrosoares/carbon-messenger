//! End-to-end tests for announcement channels (ticket #33): creating one,
//! only roles holding Post Announcements posting into it while everyone with
//! access reads it, and a manager of another server following it so new
//! announcements are copied into a channel of their server with their source.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelFollow, ChannelKind, CreateChannelRequest, CreateRoleRequest,
    CreateServerRequest, FollowChannelRequest, Invite, Message, MessagesResponse, Permissions,
    RegisterRequest, Server, ServerDetail, ServerEvent, SetMemberRolesRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/webhooks.rs)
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

async fn invite_and_join(server: &TestServer, owner: &str, guest: &str, server_id: Uuid) -> Invite {
    let invite: Invite = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/invites")))
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(guest)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    invite
}

async fn post_message(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    content: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(token)
        .json(&carbonis_protocol::SendMessageRequest {
            content: content.into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
}

async fn history(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
) -> Vec<Message> {
    let body: MessagesResponse = reqwest::Client::new()
        .get(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body.messages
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
// AC 1: a permitted user creates an announcement channel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permitted_user_creates_an_announcement_channel() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "News Server").await;

    // Alice creates an announcement channel; the kind comes back as
    // `announcement` and the channel shows up in the server's channel list.
    let channel = create_channel(
        &server,
        &alice.token,
        srv.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;
    assert_eq!(channel.kind, ChannelKind::Announcement);
    assert_eq!(channel.name, "announcements");
    assert_eq!(channel.server_id, srv.id);

    let detail = server_detail(&server, &alice.token, srv.id).await;
    let listed = detail.channels.iter().find(|c| c.id == channel.id).unwrap();
    assert_eq!(listed.kind, ChannelKind::Announcement);
    // The server's ordinary channel is still a text channel.
    assert_eq!(detail.channels[0].kind, ChannelKind::Text);

    // A member who is not in the server cannot create one.
    let bob = register(&server, "bob@example.com", "password123").await;
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&bob.token)
        .json(&CreateChannelRequest {
            name: "sneaky".into(),
            kind: Some(ChannelKind::Announcement),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // A member may: CREATE_CHANNEL is one of the permissions @everyone holds.
    invite_and_join(&server, &alice.token, &bob.token, srv.id).await;
    let bob_channel = create_channel(
        &server,
        &bob.token,
        srv.id,
        "dev-notes",
        ChannelKind::Announcement,
    )
    .await;
    assert_eq!(bob_channel.kind, ChannelKind::Announcement);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// AC 2: only permitted roles post; everyone with access reads
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_post_announcements_roles_post_others_read() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "News Server").await;
    invite_and_join(&server, &alice.token, &bob.token, srv.id).await;
    invite_and_join(&server, &alice.token, &carol.token, srv.id).await;

    let channel = create_channel(
        &server,
        &alice.token,
        srv.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;

    // A role that may post announcements, given to Bob.
    let announcer: carbonis_protocol::Role = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateRoleRequest {
            name: "Announcer".into(),
            permissions: Some(Permissions::POST_ANNOUNCEMENTS),
            position: Some(2),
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
            role_ids: vec![announcer.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Bob, holding Post Announcements, posts.
    let resp = post_message(
        &server,
        &bob.token,
        srv.id,
        channel.id,
        "Release 1.0 is out",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let message: Message = resp.json().await.unwrap();
    assert_eq!(message.content, "Release 1.0 is out");
    assert_eq!(message.author_id, bob.user.id);
    assert!(
        message.forwarded_from.is_none(),
        "an original is not a copy"
    );

    // Carol has no such role: her direct post is refused, even though she can
    // read the channel.
    let resp = post_message(&server, &carol.token, srv.id, channel.id, "let me post").await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The owner posts too (implicitly holds every permission).
    let resp = post_message(
        &server,
        &alice.token,
        srv.id,
        channel.id,
        "and a second one",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    // Carol reads the channel's history: both announcements are there.
    let messages = history(&server, &carol.token, srv.id, channel.id).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, "Release 1.0 is out");
    assert_eq!(messages[1].content, "and a second one");

    // An ordinary text channel still accepts posts from anyone who may post.
    let text = detail_channel(&server, &alice.token, srv.id, "general").await;
    let resp = post_message(&server, &carol.token, srv.id, text.id, "hello").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    server.stop().await;
}

async fn detail_channel(server: &TestServer, token: &str, server_id: Uuid, name: &str) -> Channel {
    let detail = server_detail(server, token, server_id).await;
    detail
        .channels
        .iter()
        .find(|c| c.name == name)
        .cloned()
        .expect("channel exists")
}

// ---------------------------------------------------------------------------
// AC 3: a manager of another server follows it; copies show their source
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manager_of_another_server_follows_and_receives_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let news = create_server(&server, &alice.token, "News Server").await;
    let other = create_server(&server, &bob.token, "Other Server").await;

    // Bob has access to the announcement channel: he is a member of the news
    // server, and a manager of his own server.
    invite_and_join(&server, &alice.token, &bob.token, news.id).await;

    let source = create_channel(
        &server,
        &alice.token,
        news.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;
    let target = detail_channel(&server, &bob.token, other.id, "general").await;

    // Bob, the owner of the other server, follows the announcement channel
    // into that server's general channel.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let follow: ChannelFollow = resp.json().await.unwrap();
    assert_eq!(follow.source_channel_id, source.id);
    assert_eq!(follow.target_server_id, other.id);
    assert_eq!(follow.target_server_name, "Other Server");
    assert_eq!(follow.target_channel_id, target.id);
    assert_eq!(follow.target_channel_name, "general");
    assert_eq!(follow.followed_by, bob.user.id);

    // The follow is listed on the announcement channel.
    let follows: Vec<ChannelFollow> = reqwest::Client::new()
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/follows",
            news.id, source.id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(follows.len(), 1);
    assert_eq!(follows[0].target_channel_id, target.id);

    // Alice posts an announcement.
    let resp = post_message(&server, &alice.token, news.id, source.id, "Big news!").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    // The copy lands in the target channel, marked with its source.
    let copies = history(&server, &bob.token, other.id, target.id).await;
    assert_eq!(copies.len(), 1);
    let copy = &copies[0];
    assert_eq!(copy.content, "Big news!");
    assert_eq!(copy.author_id, alice.user.id);
    assert_eq!(copy.author_name, "alice");
    assert_eq!(copy.channel_id, target.id);
    let src = copy.forwarded_from.as_ref().expect("copy shows its source");
    assert_eq!(src.server_id, news.id);
    assert_eq!(src.server_name, "News Server");
    assert_eq!(src.channel_id, source.id);
    assert_eq!(src.channel_name, "announcements");

    // The original in the announcement channel is not marked as a copy.
    let originals = history(&server, &alice.token, news.id, source.id).await;
    assert!(originals[0].forwarded_from.is_none());

    // A copy in an ordinary text channel is not copied anywhere else.
    let resp = post_message(&server, &bob.token, other.id, target.id, "reply here").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let copies = history(&server, &bob.token, other.id, target.id).await;
    assert_eq!(copies.len(), 2);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// AC 3 (live): the copy is delivered to the target server's members quickly
// ---------------------------------------------------------------------------

#[tokio::test]
async fn copy_is_delivered_live_to_the_following_server() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let news = create_server(&server, &alice.token, "News Server").await;
    let other = create_server(&server, &bob.token, "Other Server").await;

    // Bob has access to the announcement channel.
    invite_and_join(&server, &alice.token, &bob.token, news.id).await;

    let source = create_channel(
        &server,
        &alice.token,
        news.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;
    let target = detail_channel(&server, &bob.token, other.id, "general").await;

    reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();

    // Bob is connected over the WebSocket.
    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws must connect");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // Alice posts an announcement.
    let resp = post_message(
        &server,
        &alice.token,
        news.id,
        source.id,
        "Live announcement",
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    // Bob receives the copy live, with its source, in his own server. He is a
    // member of both servers, so the original may reach him too; what matters
    // is that the copy arrives in his server within a second (NFR-1).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut copy = None;
    while copy.is_none() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = tokio::time::timeout(left, next_event(&mut ws))
            .await
            .expect("copy not delivered within 1s");
        if let ServerEvent::MessageCreated {
            server_id,
            channel_id,
            message,
        } = event
        {
            if server_id == other.id {
                assert_eq!(channel_id, target.id);
                assert_eq!(message.content, "Live announcement");
                let src = message.forwarded_from.expect("copy shows its source");
                assert_eq!(src.server_id, news.id);
                assert_eq!(src.server_name, "News Server");
                assert_eq!(src.channel_id, source.id);
                assert_eq!(src.channel_name, "announcements");
                copy = Some(());
            }
        }
    }
    assert!(copy.is_some());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// AC 4: unfollowing stops the copies
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unfollowing_stops_the_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let news = create_server(&server, &alice.token, "News Server").await;
    let other = create_server(&server, &bob.token, "Other Server").await;

    // Bob has access to the announcement channel.
    invite_and_join(&server, &alice.token, &bob.token, news.id).await;

    let source = create_channel(
        &server,
        &alice.token,
        news.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;
    let target = detail_channel(&server, &bob.token, other.id, "general").await;

    reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();

    // One announcement is copied.
    let resp = post_message(&server, &alice.token, news.id, source.id, "first").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        history(&server, &bob.token, other.id, target.id)
            .await
            .len(),
        1
    );

    // Bob unfollows.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/channels/{}/follow/{}/{}",
            news.id, source.id, other.id, target.id
        )))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // The follow is gone from the list.
    let follows: Vec<ChannelFollow> = reqwest::Client::new()
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/follows",
            news.id, source.id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(follows.is_empty());

    // A later announcement is not copied; the earlier copy stays.
    let resp = post_message(&server, &alice.token, news.id, source.id, "second").await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let copies = history(&server, &bob.token, other.id, target.id).await;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].content, "first");

    // Unfollowing again is refused.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/channels/{}/follow/{}/{}",
            news.id, source.id, other.id, target.id
        )))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// follow permission enforcement (NFR-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn follow_requires_access_and_management() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;
    let news = create_server(&server, &alice.token, "News Server").await;
    let other = create_server(&server, &bob.token, "Other Server").await;

    let source = create_channel(
        &server,
        &alice.token,
        news.id,
        "announcements",
        ChannelKind::Announcement,
    )
    .await;
    let target = detail_channel(&server, &bob.token, other.id, "general").await;

    // Carol is in neither server: she cannot follow.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&carol.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob is in the other server but not the news server: he cannot read the
    // source, so he cannot follow it.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Alice can read the source but does not manage the other server.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&alice.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // A member of the news server who can read the source but manages nothing
    // cannot follow either.
    invite_and_join(&server, &alice.token, &carol.token, news.id).await;
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&carol.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob now joins the news server, so he can read its channels. What is
    // refused from here on is the follow itself, not access.
    invite_and_join(&server, &alice.token, &bob.token, news.id).await;

    // A channel cannot follow itself.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: news.id,
            channel_id: source.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // An ordinary text channel cannot be followed.
    let text = detail_channel(&server, &alice.token, news.id, "general").await;
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, text.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: target.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // A target channel that is not in the target server is refused.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/follow",
            news.id, source.id
        )))
        .bearer_auth(&bob.token)
        .json(&FollowChannelRequest {
            server_id: other.id,
            channel_id: source.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // Nothing was copied: no announcement was ever posted.
    assert!(history(&server, &bob.token, other.id, target.id)
        .await
        .is_empty());

    server.stop().await;
}
