//! End-to-end tests for the developer API for bots (ticket #15): creating a
//! bot, adding it to a server, the bot reading and posting within its
//! permissions, and token reset invalidating the old token.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Bot, CreateBotRequest, CreateServerRequest, Invite, Member, Message,
    RegisterRequest, SendMessageRequest, Server, ServerDetail, ServerEvent, SetMemberRolesRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/api.rs)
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

async fn create_bot(server: &TestServer, token: &str, name: &str) -> Bot {
    let resp = reqwest::Client::new()
        .post(server.url("/api/bots"))
        .bearer_auth(token)
        .json(&CreateBotRequest { name: name.into() })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn add_bot(server: &TestServer, token: &str, server_id: Uuid, bot_id: Uuid) -> Member {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/bots/{bot_id}")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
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

// ---------------------------------------------------------------------------
// create a bot, add it to a server, see it marked as a bot
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bot_create_add_and_member_list() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Bot Server").await;

    // Alice creates a bot; the token comes back once.
    let bot = create_bot(&server, &alice.token, "Helper").await;
    assert_eq!(bot.username, "Helper");
    assert_eq!(bot.owner_id, alice.user.id);
    let token = bot.token.clone().expect("token on create");
    assert!(!token.is_empty());

    // The bot is not a member yet.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    assert!(!detail.members.iter().any(|m| m.user_id == bot.id));

    // Alice adds the bot to her server.
    let member = add_bot(&server, &alice.token, srv.id, bot.id).await;
    assert_eq!(member.user_id, bot.id);
    assert!(member.is_bot, "the bot must be marked as a bot");

    // The member list shows the bot, marked as a bot.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let listed = detail
        .members
        .iter()
        .find(|m| m.user_id == bot.id)
        .expect("bot in member list");
    assert!(listed.is_bot);
    assert_eq!(listed.username, "Helper");
    // Alice herself is not a bot.
    assert!(
        !detail
            .members
            .iter()
            .find(|m| m.user_id == alice.user.id)
            .unwrap()
            .is_bot
    );

    // The bot list shows the bot but never its token.
    let bots: Vec<Bot> = reqwest::Client::new()
        .get(server.url("/api/bots"))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0].id, bot.id);
    assert!(bots[0].token.is_none(), "the token must not be listed");

    // Adding the same bot twice is a conflict.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/bots/{}", srv.id, bot.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    server.stop().await;
}

#[tokio::test]
async fn only_the_manager_may_add_a_bot() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Private").await;

    // Bob joins the server but does not manage it.
    let invite: Invite = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();

    // Alice creates a bot; Bob tries to add it to the server: refused.
    let bot = create_bot(&server, &alice.token, "AliceBot").await;
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/bots/{}", srv.id, bot.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob creates his own bot; Alice tries to add it: refused (not her bot).
    let bob_bot = create_bot(&server, &bob.token, "BobBot").await;
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/bots/{}", srv.id, bob_bot.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/bots/{}", srv.id, bot.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let resp = reqwest::Client::new()
        .post(server.url("/api/bots"))
        .json(&CreateBotRequest { name: "x".into() })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the bot receives a message over the live connection and replies
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bot_receives_message_and_replies() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Bot Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let bot = create_bot(&server, &alice.token, "Echo").await;
    let token = bot.token.clone().unwrap();
    add_bot(&server, &alice.token, srv.id, bot.id).await;

    // The bot connects over the WebSocket with its token.
    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&token)))
        .await
        .expect("bot ws must connect with its token");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // Alice posts a message; the bot receives it live.
    let messages_path = format!("/api/servers/{}/channels/{}/messages", srv.id, channel_id);
    reqwest::Client::new()
        .post(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "hello bot".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();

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
            assert_eq!(message.content, "hello bot");
            assert_eq!(message.author_id, alice.user.id);
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    // The bot replies through the HTTP API with its token.
    let reply: Message = reqwest::Client::new()
        .post(server.url(&messages_path))
        .bearer_auth(&token)
        .json(&SendMessageRequest {
            content: "hello human".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply.author_id, bot.id);
    assert_eq!(reply.author_name, "Echo");
    assert_eq!(reply.content, "hello human");

    // Alice sees the reply in the history.
    let page: carbonis_protocol::MessagesResponse = reqwest::Client::new()
        .get(server.url(&messages_path))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(page.messages.iter().any(|m| m.id == reply.id));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the bot cannot read or post where its roles do not allow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bot_is_limited_by_its_roles() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv_a = create_server(&server, &alice.token, "Server A").await;
    let srv_b = create_server(&server, &alice.token, "Server B").await;
    let detail_a = server_detail(&server, &alice.token, srv_a.id).await;
    let detail_b = server_detail(&server, &alice.token, srv_b.id).await;
    let channel_a = detail_a.channels[0].id;
    let channel_b = detail_b.channels[0].id;

    let bot = create_bot(&server, &alice.token, "Limited").await;
    let token = bot.token.clone().unwrap();
    // The bot is only a member of Server A.
    add_bot(&server, &alice.token, srv_a.id, bot.id).await;

    let client = reqwest::Client::new();

    // Reading Server B's history is refused: the bot is not a member.
    let resp = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_b.id, channel_b
        )))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Posting in Server B is refused too.
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_b.id, channel_b
        )))
        .bearer_auth(&token)
        .json(&SendMessageRequest {
            content: "sneaky".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Reading Server B's detail (member list included) is refused.
    let resp = client
        .get(server.url(&format!("/api/servers/{}", srv_b.id)))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The bot's roles do not include MANAGE_ROLES: it cannot assign roles.
    let resp = client
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv_a.id, bot.id
        )))
        .bearer_auth(&token)
        .json(&SetMemberRolesRequest { role_ids: vec![] })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The bot cannot add itself to Server B (it does not manage it).
    let resp = client
        .post(server.url(&format!("/api/servers/{}/bots/{}", srv_b.id, bot.id)))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Within Server A the bot works: it can read and post.
    let resp = client
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_a.id, channel_a
        )))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_a.id, channel_a
        )))
        .bearer_auth(&token)
        .json(&SendMessageRequest {
            content: "allowed".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // The bot's live connection only receives Server A's events.
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(Some(&token)))
        .await
        .expect("bot ws");
    let _ready = next_event(&mut ws).await;
    // Alice posts in Server B, where the bot is not a member.
    client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_b.id, channel_b
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "not for you".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    // Alice posts in Server A, where the bot is a member.
    client
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv_a.id, channel_a
        )))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "for you".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("event not delivered within 1s");
    match received {
        ServerEvent::MessageCreated {
            channel_id: cid,
            message,
            ..
        } => {
            assert_eq!(cid, channel_a, "the bot must not see Server B");
            assert_eq!(message.content, "for you");
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// resetting the token disconnects the old one
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reset_token_disconnects_old_token() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Bot Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let bot = create_bot(&server, &alice.token, "Resettable").await;
    let old_token = bot.token.clone().unwrap();
    add_bot(&server, &alice.token, srv.id, bot.id).await;

    // The bot is live with the old token.
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(Some(&old_token)))
        .await
        .expect("bot ws with old token");
    let _ready = next_event(&mut ws).await;

    // The old token works over HTTP.
    let resp = reqwest::Client::new()
        .get(server.url("/api/me"))
        .bearer_auth(&old_token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Alice resets the token.
    let new_bot: Bot = reqwest::Client::new()
        .post(server.url(&format!("/api/bots/{}/reset-token", bot.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_token = new_bot.token.clone().expect("token on reset");
    assert_ne!(new_token, old_token);

    // The old token's live connection is closed.
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None => return true,
                Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return true,
                Some(Ok(_)) => continue,
                Some(Err(_)) => return true,
            }
        }
    })
    .await
    .expect("the old connection must be closed after a reset");
    assert!(closed);

    // The old token is refused over HTTP.
    let resp = reqwest::Client::new()
        .get(server.url("/api/me"))
        .bearer_auth(&old_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // The old token cannot open a new connection either.
    let err = tokio_tungstenite::connect_async(server.ws_url(Some(&old_token)))
        .await
        .expect_err("ws with the old token must be refused");
    assert!(
        format!("{err:?}").contains("401") || format!("{err:?}").contains("Http"),
        "unexpected error: {err:?}"
    );

    // The new token works.
    let resp = reqwest::Client::new()
        .get(server.url("/api/me"))
        .bearer_auth(&new_token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let (mut ws2, _) = tokio_tungstenite::connect_async(server.ws_url(Some(&new_token)))
        .await
        .expect("bot ws with new token");
    let ready = next_event(&mut ws2).await;
    assert!(matches!(ready, ServerEvent::Ready));

    // The bot can still post with the new token.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/messages",
            srv.id, channel_id
        )))
        .bearer_auth(&new_token)
        .json(&SendMessageRequest {
            content: "still here".into(),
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
async fn only_the_owner_may_reset_a_token() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let bot = create_bot(&server, &alice.token, "AliceBot").await;

    // Bob cannot reset Alice's bot (404, so bot ids are not leaked).
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/bots/{}/reset-token", bot.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    // Unauthenticated callers get 401.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/bots/{}/reset-token", bot.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Alice can.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/bots/{}/reset-token", bot.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the bot's password is stored as a salted hash like every other user's
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bot_password_is_stored_as_argon2_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
    let server = TestServer::start(&db_path).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bot = create_bot(&server, &alice.token, "Hashed").await;

    let db = open_db(&db_path).await.unwrap();
    let row: (String, i64) = sqlx::query_as("SELECT password_hash, is_bot FROM users WHERE id = ?")
        .bind(bot.id.to_string())
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(
        row.0.starts_with("$argon2"),
        "bot password not stored as an argon2 hash: {}",
        row.0
    );
    assert_eq!(row.1, 1, "the user row must be marked as a bot");

    server.stop().await;
}
