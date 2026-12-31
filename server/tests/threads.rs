//! End-to-end tests for threads (ticket #20): starting a thread from a
//! message, posting in it, the channel's thread list, live delivery,
//! persistence across restarts, and the access rules.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateServerRequest,
    CreateThreadRequest, MessagesResponse, RegisterRequest, Server, ServerEvent, Thread,
    ThreadsResponse,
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

async fn invite_and_join(server: &TestServer, owner: &str, guest: &str, server_id: Uuid) {
    let invite: carbonis_protocol::Invite = reqwest::Client::new()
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
}

async fn post_message(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    content: &str,
) -> carbonis_protocol::Message {
    let resp = reqwest::Client::new()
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
        .unwrap();
    assert!(resp.status().is_success(), "post failed: {}", resp.status());
    resp.json().await.unwrap()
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

/// A database path in its own directory. Dropping the `TempDir` removes the
/// database together with its `-wal` and `-shm` files.
fn temp_db(name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::Builder::new()
        .prefix(&format!("carbonis-threads-{name}-"))
        .tempdir()
        .unwrap();
    let path = dir.path().join("carbonis.db").to_str().unwrap().to_string();
    (dir, path)
}

struct Threads {
    _tmp: tempfile::TempDir,
    server: TestServer,
    db_path: String,
    owner: AuthResponse,
    guest: AuthResponse,
    server_id: Uuid,
    channel: Channel,
}

async fn setup(name: &str) -> Threads {
    let (tmp, db_path) = temp_db(name);
    let server = TestServer::start(&db_path).await;
    let owner = register(&server, "owner@example.com", "password123").await;
    let guest = register(&server, "guest@example.com", "password123").await;
    let server_id = create_server(&server, &owner.token, "Games").await.id;
    invite_and_join(&server, &owner.token, &guest.token, server_id).await;
    let channel = create_channel(
        &server,
        &owner.token,
        server_id,
        "general",
        ChannelKind::Text,
    )
    .await;
    Threads {
        _tmp: tmp,
        server,
        db_path,
        owner,
        guest,
        server_id,
        channel,
    }
}

fn threads_path(t: &Threads) -> String {
    format!(
        "/api/servers/{sid}/channels/{cid}/threads",
        sid = t.server_id,
        cid = t.channel.id
    )
}

async fn create_thread(t: &Threads, token: &str, parent_message_id: i64, title: &str) -> Thread {
    let resp = reqwest::Client::new()
        .post(t.server.url(&threads_path(t)))
        .bearer_auth(token)
        .json(&CreateThreadRequest {
            parent_message_id,
            title: title.into(),
        })
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "create thread: {}",
        resp.status()
    );
    resp.json().await.unwrap()
}

async fn post_thread_message(
    t: &Threads,
    token: &str,
    thread_id: Uuid,
    content: &str,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(t.server.url(&format!("/api/threads/{thread_id}/messages")))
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

async fn list_thread_messages(t: &Threads, token: &str, thread_id: Uuid) -> MessagesResponse {
    let resp = reqwest::Client::new()
        .get(t.server.url(&format!("/api/threads/{thread_id}/messages")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "list thread messages: {}",
        resp.status()
    );
    resp.json().await.unwrap()
}

async fn list_threads(t: &Threads, token: &str) -> ThreadsResponse {
    let resp = reqwest::Client::new()
        .get(t.server.url(&threads_path(t)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "list threads: {}",
        resp.status()
    );
    resp.json().await.unwrap()
}

async fn channel_messages(t: &Threads, token: &str) -> MessagesResponse {
    let resp = reqwest::Client::new()
        .get(t.server.url(&format!(
            "/api/servers/{sid}/channels/{cid}/messages",
            sid = t.server_id,
            cid = t.channel.id
        )))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

#[tokio::test]
async fn a_thread_can_be_started_posted_in_listed_and_survives_a_restart() {
    let t = setup("lifecycle").await;
    let parent = post_message(
        &t.server,
        &t.owner.token,
        t.server_id,
        t.channel.id,
        "hello",
    )
    .await;

    // Start a thread from the message and post in it.
    let thread = create_thread(&t, &t.owner.token, parent.id, "chat about hello").await;
    assert_eq!(thread.parent_message_id, parent.id);
    assert_eq!(thread.channel_id, t.channel.id);
    assert_eq!(thread.reply_count, 0);

    let resp = post_thread_message(&t, &t.owner.token, thread.id, "in the thread").await;
    assert!(resp.status().is_success());
    let msg: carbonis_protocol::Message = resp.json().await.unwrap();
    assert_eq!(msg.content, "in the thread");

    // The thread view contains only the thread's messages.
    let view = list_thread_messages(&t, &t.owner.token, thread.id).await;
    assert_eq!(view.messages.len(), 1);
    assert_eq!(view.messages[0].content, "in the thread");

    // The thread message does not appear in the channel timeline.
    let timeline = channel_messages(&t, &t.owner.token).await;
    assert!(timeline
        .messages
        .iter()
        .all(|m| m.content != "in the thread"));
    assert!(timeline.messages.iter().any(|m| m.id == parent.id));

    // The thread is listed in the channel's thread list.
    let listed = list_threads(&t, &t.owner.token).await;
    assert_eq!(listed.threads.len(), 1);
    assert_eq!(listed.threads[0].id, thread.id);
    assert_eq!(listed.threads[0].reply_count, 1);

    // After a restart the thread is still there and its messages too.
    let path = threads_path(&t);
    t.server.stop().await;
    let server = TestServer::start(&t.db_path).await;
    let listed = {
        let resp = reqwest::Client::new()
            .get(server.url(&path))
            .bearer_auth(&t.owner.token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        resp.json::<ThreadsResponse>().await.unwrap()
    };
    assert_eq!(listed.threads.len(), 1);
    assert_eq!(listed.threads[0].id, thread.id);
    let view = {
        let resp = reqwest::Client::new()
            .get(server.url(&format!("/api/threads/{}/messages", thread.id)))
            .bearer_auth(&t.owner.token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        resp.json::<MessagesResponse>().await.unwrap()
    };
    assert_eq!(view.messages.len(), 1);
    assert_eq!(view.messages[0].content, "in the thread");
    server.stop().await;
}

#[tokio::test]
async fn thread_messages_are_delivered_live_without_a_reload() {
    let t = setup("live").await;
    let parent = post_message(
        &t.server,
        &t.owner.token,
        t.server_id,
        t.channel.id,
        "hello",
    )
    .await;
    let thread = create_thread(&t, &t.owner.token, parent.id, "chat").await;

    // The guest watches the channel live.
    let mut ws = connect(&t.server, &t.guest.token).await;

    // Thread creation reaches the guest.
    let resp = post_thread_message(&t, &t.guest.token, thread.id, "guest reply").await;
    assert!(resp.status().is_success());

    let mut got_message = false;
    for _ in 0..10 {
        // Skip unrelated events (e.g. presence) until the thread message.
        if let ServerEvent::ThreadMessageCreated {
            thread_id, message, ..
        } = next_event(&mut ws).await
        {
            assert_eq!(thread_id, thread.id);
            assert_eq!(message.content, "guest reply");
            got_message = true;
            break;
        }
    }
    assert!(got_message);
    t.server.stop().await;
}

#[tokio::test]
async fn a_user_without_access_to_the_channel_cannot_read_or_post_in_the_thread() {
    let t = setup("access").await;
    let parent = post_message(
        &t.server,
        &t.owner.token,
        t.server_id,
        t.channel.id,
        "hello",
    )
    .await;
    let thread = create_thread(&t, &t.owner.token, parent.id, "chat").await;

    // An outsider: registered but not a member of the server.
    let outsider = register(&t.server, "outsider@example.com", "password123").await;

    // Reading the thread is refused.
    let resp = reqwest::Client::new()
        .get(
            t.server
                .url(&format!("/api/threads/{}/messages", thread.id)),
        )
        .bearer_auth(&outsider.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Posting in the thread is refused.
    let resp = post_thread_message(&t, &outsider.token, thread.id, "sneaky").await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The thread list of the channel is refused too.
    let resp = reqwest::Client::new()
        .get(t.server.url(&threads_path(&t)))
        .bearer_auth(&outsider.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The message never landed.
    let view = list_thread_messages(&t, &t.owner.token, thread.id).await;
    assert!(view.messages.is_empty());

    t.server.stop().await;
}

#[tokio::test]
async fn a_thread_cannot_be_started_from_a_message_of_another_channel() {
    let t = setup("parent").await;
    let other = create_channel(
        &t.server,
        &t.owner.token,
        t.server_id,
        "other",
        ChannelKind::Text,
    )
    .await;
    let foreign = post_message(
        &t.server,
        &t.owner.token,
        t.server_id,
        other.id,
        "elsewhere",
    )
    .await;

    let resp = reqwest::Client::new()
        .post(t.server.url(&threads_path(&t)))
        .bearer_auth(&t.owner.token)
        .json(&CreateThreadRequest {
            parent_message_id: foreign.id,
            title: "wrong parent".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    t.server.stop().await;
}
