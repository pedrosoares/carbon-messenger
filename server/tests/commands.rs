//! End-to-end tests for bot slash commands (ticket #35): registering, listing,
//! running, the bot's reply, the time limit and channel permissions.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use carbonis_protocol::{
    AuthResponse, Bot, CommandDefinition, CommandOption, CommandOptionKind, CreateBotRequest,
    CreateServerRequest, InteractionReplyRequest, Invite, InvokeCommandRequest, Message,
    MessagesResponse, OptionValue, Permissions, RegisterCommandsRequest, RegisterRequest, Server,
    ServerDetail, ServerEvent, SlashCommand,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use reqwest::StatusCode;
use uuid::Uuid;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A running server with an owner, a second member, and a bot that has
/// registered `/greet`.
struct World {
    base: String,
    _db: tempfile::TempDir,
    pool: carbonis_server::state::Db,
    http: reqwest::Client,
    owner: AuthResponse,
    member: AuthResponse,
    server: Server,
    channel: Uuid,
    bot: Bot,
    bot_token: String,
}

fn greet() -> CommandDefinition {
    let option = |name: &str, kind, required| CommandOption {
        name: name.into(),
        description: "an option".into(),
        kind,
        required,
    };
    CommandDefinition {
        name: "greet".into(),
        description: "Greet someone".into(),
        options: vec![
            option("who", CommandOptionKind::String, true),
            option("times", CommandOptionKind::Integer, false),
            option("loud", CommandOptionKind::Boolean, false),
        ],
    }
}

async fn ok<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> T {
    let response = request.send().await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    response.json().await.unwrap()
}

impl World {
    async fn start(timeout: Duration) -> Self {
        let db = tempfile::tempdir().unwrap();
        let pool = open_db(db.path().join("carbonis.db").to_str().unwrap())
            .await
            .unwrap();
        let mut state = AppState::new(pool.clone(), Arc::new(Hub::default()));
        state.command_timeout = timeout;
        let app = routes::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let http = reqwest::Client::new();
        let register = |email: &str| {
            ok::<AuthResponse>(
                http.post(format!("{base}/api/register"))
                    .json(&RegisterRequest {
                        email: email.into(),
                        password: "password123".into(),
                        username: None,
                    }),
            )
        };
        let owner = register("owner@example.com").await;
        let member = register("member@example.com").await;
        let server: Server = ok(http
            .post(format!("{base}/api/servers"))
            .bearer_auth(&owner.token)
            .json(&CreateServerRequest { name: "S".into() }))
        .await;
        let detail: ServerDetail = ok(http
            .get(format!("{base}/api/servers/{}", server.id))
            .bearer_auth(&owner.token))
        .await;
        let invite: Invite = ok(http
            .post(format!("{base}/api/servers/{}/invites", server.id))
            .bearer_auth(&owner.token))
        .await;
        http.post(format!("{base}/api/invites/{}/join", invite.code))
            .bearer_auth(&member.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let bot: Bot = ok(http
            .post(format!("{base}/api/bots"))
            .bearer_auth(&owner.token)
            .json(&CreateBotRequest {
                name: "Greeter".into(),
            }))
        .await;
        let _: serde_json::Value = ok(http
            .post(format!("{base}/api/servers/{}/bots/{}", server.id, bot.id))
            .bearer_auth(&owner.token))
        .await;
        let bot_token = bot.token.clone().unwrap();
        let world = Self {
            base,
            _db: db,
            pool,
            http,
            owner,
            member,
            server,
            channel: detail.channels[0].id,
            bot,
            bot_token,
        };
        let status = world.register(&world.bot_token, vec![greet()]).await;
        assert_eq!(status, StatusCode::OK);
        world
    }

    async fn register(&self, token: &str, commands: Vec<CommandDefinition>) -> StatusCode {
        self.http
            .put(format!("{}/api/bots/@me/commands", self.base))
            .bearer_auth(token)
            .json(&RegisterCommandsRequest { commands })
            .send()
            .await
            .unwrap()
            .status()
    }

    fn commands_url(&self) -> String {
        format!(
            "{}/api/servers/{}/channels/{}/commands",
            self.base, self.server.id, self.channel
        )
    }

    async fn list(&self, token: &str) -> reqwest::Response {
        self.http
            .get(self.commands_url())
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }

    fn invoke(
        &self,
        token: &str,
        options: &[(&str, OptionValue)],
    ) -> impl std::future::Future<Output = reqwest::Result<reqwest::Response>> {
        self.http
            .post(self.commands_url())
            .bearer_auth(token)
            .json(&InvokeCommandRequest {
                bot_id: self.bot.id,
                name: "greet".into(),
                options: options
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect::<BTreeMap<_, _>>(),
            })
            .send()
    }

    async fn answer(&self, token: &str, interaction: Uuid, content: &str) -> StatusCode {
        self.http
            .post(format!(
                "{}/api/interactions/{interaction}/reply",
                self.base
            ))
            .bearer_auth(token)
            .json(&InteractionReplyRequest {
                content: content.into(),
            })
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn history(&self) -> Vec<Message> {
        let page: MessagesResponse = ok(self
            .http
            .get(format!(
                "{}/api/servers/{}/channels/{}/messages",
                self.base, self.server.id, self.channel
            ))
            .bearer_auth(&self.owner.token))
        .await;
        page.messages
    }

    /// Deny (or restore) Post Message in the channel for `@everyone`.
    async fn set_everyone_posting(&self, deny: bool) {
        let bit = if deny {
            Permissions::POST_MESSAGE.0 as i64
        } else {
            0
        };
        sqlx::query("DELETE FROM channel_role_overrides WHERE channel_id = ?")
            .bind(self.channel.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny)
             SELECT ?, id, 0, ? FROM roles WHERE server_id = ? AND managed = 1",
        )
        .bind(self.channel.to_string())
        .bind(bit)
        .bind(self.server.id.to_string())
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn connect_bot(&self) -> Socket {
        let url = format!(
            "{}/api/ws?token={}",
            self.base.replacen("http", "ws", 1),
            self.bot_token
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        assert_eq!(next_event(&mut socket).await, ServerEvent::Ready);
        socket
    }
}

async fn next_event(socket: &mut Socket) -> ServerEvent {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("no event")
            .unwrap()
            .unwrap();
        if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

async fn next_interaction(socket: &mut Socket) -> (Uuid, BTreeMap<String, OptionValue>) {
    loop {
        if let ServerEvent::CommandInvoked {
            interaction_id,
            command,
            options,
            ..
        } = next_event(socket).await
        {
            assert_eq!(command, "greet");
            return (interaction_id, options);
        }
    }
}

#[tokio::test]
async fn register_list_run_and_reply() {
    let world = World::start(Duration::from_secs(5)).await;

    let listed: Vec<SlashCommand> = world.list(&world.member.token).await.json().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].bot_name, "Greeter");
    assert_eq!(listed[0].command, greet());

    let mut socket = world.connect_bot().await;
    let options = [
        ("who", OptionValue::String("Ada".into())),
        ("times", OptionValue::Integer(2)),
        ("loud", OptionValue::Boolean(true)),
    ];
    let bot = async {
        let (id, got) = next_interaction(&mut socket).await;
        assert_eq!(got["who"], OptionValue::String("Ada".into()));
        assert_eq!(got["times"], OptionValue::Integer(2));
        assert_eq!(got["loud"], OptionValue::Boolean(true));
        // Only the invoked bot may answer, and only once.
        let other = world.answer(&world.owner.token, id, "not me").await;
        assert_eq!(other, StatusCode::NOT_FOUND);
        let first = world.answer(&world.bot_token, id, "HELLO Ada").await;
        assert_eq!(first, StatusCode::CREATED);
        let again = world.answer(&world.bot_token, id, "twice").await;
        assert_eq!(again, StatusCode::NOT_FOUND);
    };
    let (response, ()) = tokio::join!(world.invoke(&world.member.token, &options), bot);
    let response = response.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let message: Message = response.json().await.unwrap();
    assert_eq!(message.content, "HELLO Ada");
    assert_eq!(message.author_id, world.bot.id);

    let history = world.history().await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].content, "HELLO Ada");
}

#[tokio::test]
async fn silent_or_offline_bot_is_an_error() {
    let world = World::start(Duration::from_millis(300)).await;
    let options = [("who", OptionValue::String("Ada".into()))];

    let offline = world.invoke(&world.member.token, &options).await.unwrap();
    assert_eq!(offline.status(), StatusCode::GATEWAY_TIMEOUT);

    let mut socket = world.connect_bot().await;
    let silent = world.invoke(&world.member.token, &options).await.unwrap();
    assert_eq!(silent.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(silent
        .text()
        .await
        .unwrap()
        .contains("did not answer in time"));

    // A late answer is refused and nothing is posted.
    let (id, _) = next_interaction(&mut socket).await;
    let late = world.answer(&world.bot_token, id, "too late").await;
    assert_eq!(late, StatusCode::NOT_FOUND);
    assert!(world.history().await.is_empty());
}

#[tokio::test]
async fn channel_permissions_apply_to_user_and_bot() {
    let world = World::start(Duration::from_secs(5)).await;
    let mut socket = world.connect_bot().await;
    let options = [("who", OptionValue::String("Ada".into()))];

    // Nobody but the owner may post: the member cannot list or run.
    world.set_everyone_posting(true).await;
    let list = world.list(&world.member.token).await;
    assert_eq!(list.status(), StatusCode::FORBIDDEN);
    let run = world.invoke(&world.member.token, &options).await.unwrap();
    assert_eq!(run.status(), StatusCode::FORBIDDEN);

    // The owner may post but the bot may not: not offered, not runnable.
    let listed: Vec<SlashCommand> = world.list(&world.owner.token).await.json().await.unwrap();
    assert!(listed.is_empty());
    let run = world.invoke(&world.owner.token, &options).await.unwrap();
    assert_eq!(run.status(), StatusCode::FORBIDDEN);
    assert!(world.history().await.is_empty());

    // The bot loses the right while it is working: its reply is refused and
    // the user is told.
    world.set_everyone_posting(false).await;
    let bot = async {
        let (id, _) = next_interaction(&mut socket).await;
        world.set_everyone_posting(true).await;
        let status = world.answer(&world.bot_token, id, "hi").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    };
    let (response, ()) = tokio::join!(world.invoke(&world.owner.token, &options), bot);
    assert_eq!(response.unwrap().status(), StatusCode::FORBIDDEN);
    assert!(world.history().await.is_empty());
}

#[tokio::test]
async fn bad_registrations_and_options_are_refused() {
    let world = World::start(Duration::from_secs(5)).await;

    // A person is not a bot; names must be lowercase words.
    let person = world.register(&world.owner.token, vec![greet()]).await;
    assert_eq!(person, StatusCode::FORBIDDEN);
    let mut bad = greet();
    bad.name = "Not OK".into();
    let status = world.register(&world.bot_token, vec![bad]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let status = world
        .register(&world.bot_token, vec![greet(), greet()])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    for options in [
        vec![],
        vec![("who", OptionValue::Integer(1))],
        vec![
            ("who", OptionValue::String("a".into())),
            ("nope", OptionValue::Boolean(true)),
        ],
    ] {
        let response = world.invoke(&world.owner.token, &options).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    let anonymous = world.http.get(world.commands_url()).send().await.unwrap();
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    // Registering replaces the list.
    let status = world.register(&world.bot_token, vec![]).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Vec<SlashCommand> = world.list(&world.owner.token).await.json().await.unwrap();
    assert!(listed.is_empty());
}
