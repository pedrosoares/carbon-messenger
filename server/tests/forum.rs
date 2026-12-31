//! End-to-end tests for forum channels (ticket #12): creating one, posting,
//! listing and reading posts, live delivery, and everything that is refused.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateAutoModRuleRequest, CreateChannelRequest,
    CreateForumPostRequest, CreateServerRequest, CreateWebhookRequest, FollowChannelRequest,
    ForumPost, ForumPostsResponse, Invite, MessagesResponse, Permissions, RegisterRequest, Server,
    ServerEvent, TimeoutMemberRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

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

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(server: &TestServer, token: &str) -> Socket {
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(Some(token)))
        .await
        .expect("ws connect");
    assert_eq!(next_event(&mut ws).await, ServerEvent::Ready);
    ws
}

async fn create_post(
    server: &TestServer,
    token: &str,
    posts_path: &str,
    title: &str,
    content: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(posts_path))
        .bearer_auth(token)
        .json(&CreateForumPostRequest {
            title: title.into(),
            content: content.into(),
            tag_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
}

/// Post a reply inside a forum post (ticket #58).
async fn create_reply(
    server: &TestServer,
    token: &str,
    replies_path: &str,
    content: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(replies_path))
        .bearer_auth(token)
        .json(&CreateForumPostRequest {
            title: String::new(),
            content: content.into(),
            tag_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
}

async fn get(server: &TestServer, token: &str, path: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(server.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

/// A database path in its own directory. Dropping the `TempDir` removes the
/// database together with its `-wal` and `-shm` files.
fn temp_db(name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::Builder::new()
        .prefix(&format!("carbonis-forum-{name}-"))
        .tempdir()
        .unwrap();
    let path = dir.path().join("carbonis.db").to_str().unwrap().to_string();
    (dir, path)
}

struct Forum {
    _tmp: tempfile::TempDir,
    server: TestServer,
    db_path: String,
    owner: AuthResponse,
    guest: AuthResponse,
    server_id: Uuid,
    channel: Channel,
    posts: String,
}

async fn setup(name: &str) -> Forum {
    let (tmp, db_path) = temp_db(name);
    let server = TestServer::start(&db_path).await;
    let owner = register(&server, "owner@example.com", "password123").await;
    let guest = register(&server, "guest@example.com", "password123").await;
    let server_id = create_server(&server, &owner.token, "Games").await.id;
    invite_and_join(&server, &owner.token, &guest.token, server_id).await;
    let channel =
        create_channel(&server, &owner.token, server_id, "bugs", ChannelKind::Forum).await;
    let posts = format!("/api/servers/{server_id}/channels/{}/posts", channel.id);
    Forum {
        _tmp: tmp,
        server,
        db_path,
        owner,
        guest,
        server_id,
        channel,
        posts,
    }
}

/// Deny `permission` to @everyone on one channel. There is no API for channel
/// overrides yet, so it is written to the database. Calling it twice for the
/// same channel adds the second permission to the same override row.
async fn deny(forum: &Forum, permission: Permissions) {
    let db = open_db(&forum.db_path).await.unwrap();
    sqlx::query(
        "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny)
         SELECT ?, id, 0, ? FROM roles WHERE server_id = ? AND managed = 1
         ON CONFLICT(channel_id, role_id) DO UPDATE
         SET deny = channel_role_overrides.deny | excluded.deny",
    )
    .bind(forum.channel.id.to_string())
    .bind(permission.bits() as i64)
    .bind(forum.server_id.to_string())
    .execute(&db)
    .await
    .unwrap();
}

#[tokio::test]
async fn posts_are_listed_newest_first_delivered_live_and_kept() {
    let f = setup("live").await;
    assert_eq!(f.channel.kind, ChannelKind::Forum);
    let mut ws = connect(&f.server, &f.guest.token).await;

    let resp = create_post(&f.server, &f.owner.token, &f.posts, " First ", "one").await;
    assert_eq!(resp.status(), 201);
    let first: ForumPost = resp.json().await.unwrap();
    assert_eq!(first.title, "First");
    assert_eq!(
        next_event(&mut ws).await,
        ServerEvent::ForumPostCreated {
            server_id: f.server_id,
            post: first.clone(),
        }
    );
    let second: ForumPost = create_post(&f.server, &f.guest.token, &f.posts, "Second", "two")
        .await
        .json()
        .await
        .unwrap();

    // Post texts are not channel chat.
    let history: MessagesResponse = get(
        &f.server,
        &f.guest.token,
        &format!(
            "/api/servers/{}/channels/{}/messages",
            f.server_id, f.channel.id
        ),
    )
    .await
    .json()
    .await
    .unwrap();
    assert!(history.messages.is_empty());

    // Still there after a server restart.
    f.server.stop().await;
    let server = TestServer::start(&f.db_path).await;
    let list: ForumPostsResponse = get(&server, &f.guest.token, &f.posts)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(list.posts, vec![second, first.clone()]);
    let read: ForumPost = get(
        &server,
        &f.guest.token,
        &format!("{}/{}", f.posts, first.id),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(read, first);
    server.stop().await;
}

/// Latest activity (the default) moves a post with a new reply to the top;
/// Newest orders by creation time and replies do not move a post (ticket #59).
#[tokio::test]
async fn post_list_sorts_by_latest_activity_or_newest() {
    let f = setup("sort").await;
    let old: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "Old", "a")
        .await
        .json()
        .await
        .unwrap();
    let new: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "New", "b")
        .await
        .json()
        .await
        .unwrap();
    let ids = |list: ForumPostsResponse| -> Vec<Uuid> { list.posts.iter().map(|p| p.id).collect() };
    let list = |sort: &str| format!("{}?sort={sort}", f.posts);

    let before: ForumPostsResponse = get(&f.server, &f.guest.token, &f.posts)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        ids(before),
        vec![new.id, old.id],
        "default is latest activity"
    );

    // A reply to the old post is its newest activity. The pause keeps the
    // reply's timestamp clearly after the newer post's creation.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let replies = format!("{}/{}/messages", f.posts, old.id);
    let resp = create_reply(&f.server, &f.guest.token, &replies, "bump").await;
    assert_eq!(resp.status(), 204);

    let latest: ForumPostsResponse = get(&f.server, &f.guest.token, &list("latest_activity"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(latest.posts[0].id, old.id);
    assert!(latest.posts[0].last_activity_at > old.created_at);
    assert_eq!(ids(latest), vec![old.id, new.id]);

    let newest: ForumPostsResponse = get(&f.server, &f.guest.token, &list("newest"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ids(newest), vec![new.id, old.id]);
}

#[tokio::test]
async fn without_view_channel_nothing_is_listed_read_or_received() {
    let f = setup("view").await;
    let post: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "Secret", "text")
        .await
        .json()
        .await
        .unwrap();
    deny(&f, Permissions::VIEW_CHANNEL).await;
    let mut ws = connect(&f.server, &f.guest.token).await;

    let one = format!("{}/{}", f.posts, post.id);
    assert_eq!(get(&f.server, &f.guest.token, &f.posts).await.status(), 403);
    assert_eq!(get(&f.server, &f.guest.token, &one).await.status(), 403);
    let outsider = register(&f.server, "out@example.com", "password123").await;
    assert_eq!(
        get(&f.server, &outsider.token, &f.posts).await.status(),
        403
    );

    let resp = create_post(&f.server, &f.owner.token, &f.posts, "Hidden", "text").await;
    assert_eq!(resp.status(), 201);
    // A later event the guest may see arrives first: the post was not sent.
    create_channel(
        &f.server,
        &f.owner.token,
        f.server_id,
        "after",
        ChannelKind::Text,
    )
    .await;
    assert!(matches!(
        next_event(&mut ws).await,
        ServerEvent::ChannelCreated { .. }
    ));
    f.server.stop().await;
}

#[tokio::test]
async fn posting_is_refused_without_permission_or_against_the_rules() {
    let f = setup("post").await;
    let guest = &f.guest.token;
    let long = "a".repeat(2001);
    for (title, content) in [("", "text"), ("title", " "), ("title", long.as_str())] {
        let resp = create_post(&f.server, guest, &f.posts, title, content).await;
        assert_eq!(resp.status(), 400);
    }

    let resp = reqwest::Client::new()
        .post(
            f.server
                .url(&format!("/api/servers/{}/automod", f.server_id)),
        )
        .bearer_auth(&f.owner.token)
        .json(&CreateAutoModRuleRequest {
            kind: carbonis_protocol::AutoModRuleKind::BlockedWord,
            pattern: Some("badword".into()),
            max_messages: None,
            window_secs: None,
            exempt_role_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    for (title, content) in [("badword", "text"), ("title", "a badword here")] {
        let resp = create_post(&f.server, guest, &f.posts, title, content).await;
        assert_eq!(resp.status(), 403);
    }

    let resp = reqwest::Client::new()
        .post(f.server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            f.server_id, f.guest.user.id
        )))
        .bearer_auth(&f.owner.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 600,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let resp = create_post(&f.server, guest, &f.posts, "title", "text").await;
    assert_eq!(resp.status(), 403);

    let other = register(&f.server, "other@example.com", "password123").await;
    invite_and_join(&f.server, &f.owner.token, &other.token, f.server_id).await;
    deny(&f, Permissions::POST_MESSAGE).await;
    let resp = create_post(&f.server, &other.token, &f.posts, "title", "text").await;
    assert_eq!(resp.status(), 403);

    let list: ForumPostsResponse = get(&f.server, &f.owner.token, &f.posts)
        .await
        .json()
        .await
        .unwrap();
    assert!(list.posts.is_empty());
    f.server.stop().await;
}

#[tokio::test]
async fn messages_webhooks_and_follows_cannot_target_a_forum() {
    let f = setup("refuse").await;
    let owner = &f.owner.token;
    let channel_path = format!("/api/servers/{}/channels/{}", f.server_id, f.channel.id);

    let resp = post_message(&f.server, owner, f.server_id, f.channel.id, "hi").await;
    assert_eq!(resp.status(), 400);

    let webhook: serde_json::Value = reqwest::Client::new()
        .post(f.server.url(&format!("{channel_path}/webhooks")))
        .bearer_auth(owner)
        .json(&CreateWebhookRequest {
            name: "ci".into(),
            secret: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = webhook["token"].as_str().expect("webhook token");
    let resp = reqwest::Client::new()
        .post(f.server.url(&format!("/api/webhooks/{token}")))
        .json(&serde_json::json!({ "content": "hi" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    let other = create_server(&f.server, owner, "News").await.id;
    let news = create_channel(&f.server, owner, other, "news", ChannelKind::Announcement).await;
    let resp = reqwest::Client::new()
        .post(
            f.server
                .url(&format!("/api/servers/{other}/channels/{}/follow", news.id)),
        )
        .bearer_auth(owner)
        .json(&FollowChannelRequest {
            server_id: f.server_id,
            channel_id: f.channel.id,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // A text channel has no posts.
    let text = create_channel(&f.server, owner, f.server_id, "chat", ChannelKind::Text).await;
    let posts = format!("/api/servers/{}/channels/{}/posts", f.server_id, text.id);
    let resp = create_post(&f.server, owner, &posts, "title", "text").await;
    assert_eq!(resp.status(), 400);
    f.server.stop().await;
}

/// Replies inside a post (ticket #58): listed oldest first, delivered live,
/// kept across a restart, and belonging to their post alone.
#[tokio::test]
async fn replies_are_listed_oldest_first_delivered_live_and_kept() {
    let f = setup("replies").await;
    let post: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "Bug", "text")
        .await
        .json()
        .await
        .unwrap();
    let replies = format!("{}/{}/messages", f.posts, post.id);
    let mut ws = connect(&f.server, &f.guest.token).await;

    let resp = create_reply(&f.server, &f.guest.token, &replies, "first reply").await;
    assert_eq!(resp.status(), 204);
    // The reply arrives live for the other member without reconnecting.
    match next_event(&mut ws).await {
        ServerEvent::PostReplyCreated {
            server_id,
            channel_id,
            post_id,
            message,
        } => {
            assert_eq!(server_id, f.server_id);
            assert_eq!(channel_id, f.channel.id);
            assert_eq!(post_id, post.id);
            assert_eq!(message.content, "first reply");
            assert_eq!(message.author_id, f.guest.user.id);
        }
        other => panic!("expected a reply event, got {other:?}"),
    }
    create_reply(&f.server, &f.owner.token, &replies, "second reply").await;

    // The post's own text is the first message of the discussion, then the
    // replies, oldest first.
    let page: MessagesResponse = get(&f.server, &f.guest.token, &replies)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 3);
    assert_eq!(page.messages[0].id, post.message_id);
    assert_eq!(page.messages[0].content, "text");
    assert_eq!(page.messages[1].content, "first reply");
    assert_eq!(page.messages[2].content, "second reply");

    // A reply belongs to its post alone: another post sees none of them.
    let other: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "Other", "text")
        .await
        .json()
        .await
        .unwrap();
    let other_page: MessagesResponse = get(
        &f.server,
        &f.guest.token,
        &format!("{}/{}/messages", f.posts, other.id),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(other_page.messages.len(), 1);
    assert_eq!(other_page.messages[0].id, other.message_id);

    // Still there, oldest first, after a restart.
    f.server.stop().await;
    let server = TestServer::start(&f.db_path).await;
    let page: MessagesResponse = get(&server, &f.guest.token, &replies)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(page.messages.len(), 3);
    assert_eq!(page.messages[0].id, post.message_id);
    assert_eq!(page.messages[1].content, "first reply");
    assert_eq!(page.messages[2].content, "second reply");
    server.stop().await;
}

/// Replies are refused like any other message: no View Channel means no
/// replies at all, and no Post Message, a timeout, AutoMod or an invalid
/// body means no reply, including by direct API call.
#[tokio::test]
async fn replies_are_refused_without_permission_or_against_the_rules() {
    let f = setup("reply-refuse").await;
    let post: ForumPost = create_post(&f.server, &f.owner.token, &f.posts, "Bug", "text")
        .await
        .json()
        .await
        .unwrap();
    let replies = format!("{}/{}/messages", f.posts, post.id);

    // A timed-out member cannot reply, even with every permission. This runs
    // before the denials below so the timeout is the specific cause.
    let timed = register(&f.server, "timed@example.com", "password123").await;
    invite_and_join(&f.server, &f.owner.token, &timed.token, f.server_id).await;
    let resp = reqwest::Client::new()
        .post(f.server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            f.server_id, timed.user.id
        )))
        .bearer_auth(&f.owner.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 600,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    assert_eq!(
        create_reply(&f.server, &timed.token, &replies, "hi")
            .await
            .status(),
        403
    );

    // Without View Channel: nothing is read, posted or received.
    deny(&f, Permissions::VIEW_CHANNEL).await;
    let mut ws = connect(&f.server, &f.guest.token).await;
    assert_eq!(get(&f.server, &f.guest.token, &replies).await.status(), 403);
    assert_eq!(
        create_reply(&f.server, &f.guest.token, &replies, "hi")
            .await
            .status(),
        403
    );
    // A later event the guest may see arrives first: the reply was not sent.
    create_channel(
        &f.server,
        &f.owner.token,
        f.server_id,
        "after",
        ChannelKind::Text,
    )
    .await;
    assert!(matches!(
        next_event(&mut ws).await,
        ServerEvent::ChannelCreated { .. }
    ));

    // Without Post Message.
    let other = register(&f.server, "other@example.com", "password123").await;
    invite_and_join(&f.server, &f.owner.token, &other.token, f.server_id).await;
    deny(&f, Permissions::POST_MESSAGE).await;
    assert_eq!(
        create_reply(&f.server, &other.token, &replies, "hi")
            .await
            .status(),
        403
    );

    // Invalid bodies and AutoMod are refused for a member who may post.
    let long = "a".repeat(2001);
    for content in [" ", long.as_str()] {
        assert_eq!(
            create_reply(&f.server, &f.owner.token, &replies, content)
                .await
                .status(),
            400
        );
    }
    let resp = reqwest::Client::new()
        .post(
            f.server
                .url(&format!("/api/servers/{}/automod", f.server_id)),
        )
        .bearer_auth(&f.owner.token)
        .json(&CreateAutoModRuleRequest {
            kind: carbonis_protocol::AutoModRuleKind::BlockedWord,
            pattern: Some("badword".into()),
            max_messages: None,
            window_secs: None,
            exempt_role_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    assert_eq!(
        create_reply(&f.server, &f.owner.token, &replies, "a badword here")
            .await
            .status(),
        403
    );

    // A post of another channel cannot be replied through.
    let text = create_channel(
        &f.server,
        &f.owner.token,
        f.server_id,
        "chat",
        ChannelKind::Text,
    )
    .await;
    assert_eq!(
        create_reply(
            &f.server,
            &f.owner.token,
            &format!(
                "/api/servers/{}/channels/{}/posts/{}/messages",
                f.server_id, text.id, post.id
            ),
            "hi"
        )
        .await
        .status(),
        400
    );
    f.server.stop().await;
}
