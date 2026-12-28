//! End-to-end tests for server welcome screens (ticket #34).

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateServerRequest, Invite,
    Permissions, RegisterRequest, Server, UpdateWelcomeRequest, WelcomeScreen, WelcomeSuggestion,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use reqwest::{Method, StatusCode};
use uuid::Uuid;

struct TestServer {
    base_url: String,
    db: sqlx::Pool<sqlx::Sqlite>,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(db_path: &str) -> Self {
        let db = open_db(db_path).await.expect("open db");
        let pool = db.clone();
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
            db: pool,
            shutdown: tx,
            handle,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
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
    assert!(resp.status().is_success(), "register failed");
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

async fn create_invite(server: &TestServer, token: &str, server_id: Uuid) -> Invite {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/invites")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn join(server: &TestServer, token: &str, code: &str) {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{code}/join")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

async fn create_channel(server: &TestServer, token: &str, server_id: Uuid, name: &str) -> Channel {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/channels")))
        .bearer_auth(token)
        .json(&CreateChannelRequest {
            name: name.into(),
            kind: Some(ChannelKind::Text),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn call(
    server: &TestServer,
    method: Method,
    token: &str,
    path: &str,
    body: Option<&UpdateWelcomeRequest>,
) -> (StatusCode, Option<WelcomeScreen>) {
    let mut req = reqwest::Client::new()
        .request(method, server.url(path))
        .bearer_auth(token);
    if let Some(body) = body {
        req = req.json(body);
    }
    let resp = req.send().await.unwrap();
    (resp.status(), resp.json().await.ok())
}

fn request(enabled: bool, channels: &[&Channel]) -> UpdateWelcomeRequest {
    UpdateWelcomeRequest {
        enabled,
        description: "We make games.".into(),
        channels: channels
            .iter()
            .map(|c| WelcomeSuggestion {
                channel_id: c.id,
                line: format!("about {}", c.name),
            })
            .collect(),
    }
}

fn names(screen: &WelcomeScreen) -> Vec<&str> {
    screen.channels.iter().map(|c| c.name.as_str()).collect()
}

#[tokio::test]
async fn welcome_screen_lifecycle() {
    let dir = std::env::temp_dir().join(format!("carbonis-welcome-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let server = TestServer::start(dir.join("db.sqlite").to_str().unwrap()).await;
    let owner = register(&server, "owner@example.com", "password123").await;
    let early = register(&server, "early@example.com", "password123").await;
    let newbie = register(&server, "new@example.com", "password123").await;
    let outsider = register(&server, "out@example.com", "password123").await;

    let game = create_server(&server, &owner.token, "Game").await;
    let general = create_channel(&server, &owner.token, game.id, "general").await;
    let staff = create_channel(&server, &owner.token, game.id, "staff").await;
    let invite = create_invite(&server, &owner.token, game.id).await;
    join(&server, &early.token, &invite.code).await;

    // Hide #staff from @everyone (there is no HTTP endpoint for overrides).
    sqlx::query(
        "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny)
         SELECT ?, id, 0, ? FROM roles WHERE server_id = ? AND managed = 1",
    )
    .bind(staff.id.to_string())
    .bind(Permissions::VIEW_CHANNEL.bits() as i64)
    .bind(game.id.to_string())
    .execute(&server.db)
    .await
    .unwrap();

    let path = format!("/api/servers/{}/welcome", game.id);
    let dismiss = format!("{path}/dismiss");
    let body = request(true, &[&general, &staff]);

    // Only the owner may edit; strangers cannot read or dismiss.
    for token in [&early.token, &outsider.token] {
        let (status, _) = call(&server, Method::PUT, token, &path, Some(&body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = call(&server, Method::GET, &outsider.token, &path, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&server, Method::POST, &outsider.token, &dismiss, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, saved) = call(&server, Method::PUT, &owner.token, &path, Some(&body)).await;
    assert_eq!(status, StatusCode::OK);
    let saved = saved.unwrap();
    assert_eq!(names(&saved), ["general", "staff"]);
    assert!(!saved.show, "the owner is not a new member");

    // A member from before the screen existed is not shown it.
    let (_, seen) = call(&server, Method::GET, &early.token, &path, None).await;
    assert!(!seen.unwrap().show);

    // A new member sees it, without the hidden channel, until they dismiss it.
    join(&server, &newbie.token, &invite.code).await;
    for _ in 0..2 {
        let (_, seen) = call(&server, Method::GET, &newbie.token, &path, None).await;
        let seen = seen.unwrap();
        assert!(seen.show);
        assert_eq!(seen.description, "We make games.");
        assert_eq!(names(&seen), ["general"]);
        assert_eq!(seen.channels[0].line, "about general");
    }
    let (status, _) = call(&server, Method::POST, &newbie.token, &dismiss, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, seen) = call(&server, Method::GET, &newbie.token, &path, None).await;
    assert!(!seen.unwrap().show);
    // Joining again while already a member does not bring it back.
    join(&server, &newbie.token, &invite.code).await;
    let (_, seen) = call(&server, Method::GET, &newbie.token, &path, None).await;
    assert!(!seen.unwrap().show);

    // Disabled: nobody is shown it, and members do not read the draft.
    let off = request(false, &[&general]);
    let (status, _) = call(&server, Method::PUT, &owner.token, &path, Some(&off)).await;
    assert_eq!(status, StatusCode::OK);
    join(&server, &outsider.token, &invite.code).await;
    let (_, seen) = call(&server, Method::GET, &outsider.token, &path, None).await;
    let seen = seen.unwrap();
    assert!(!seen.show && seen.description.is_empty() && seen.channels.is_empty());
    let (_, seen) = call(&server, Method::GET, &owner.token, &path, None).await;
    assert_eq!(seen.unwrap().description, "We make games.");

    // Another server's channel cannot be suggested.
    let other = create_server(&server, &owner.token, "Other").await;
    let foreign = create_channel(&server, &owner.token, other.id, "foreign").await;
    let bad = request(true, &[&foreign]);
    let (status, _) = call(&server, Method::PUT, &owner.token, &path, Some(&bad)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    server.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}
