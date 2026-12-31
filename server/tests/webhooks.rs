//! End-to-end tests for incoming webhooks (ticket #16): creating a webhook,
//! posting into a channel through its address, live delivery, revocation,
//! permission enforcement, and the size and rate limits.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateRoleRequest, CreateServerRequest, CreateWebhookRequest, Invite, Message,
    Permissions, RegisterRequest, Server, ServerDetail, ServerEvent, SetMemberRolesRequest,
    TimeoutMemberRequest, Webhook, WebhookMessageRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use serde_json::json;
use sha2::Sha256;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/bots.rs)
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

async fn create_webhook(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    name: &str,
) -> Webhook {
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/webhooks"
        )))
        .bearer_auth(token)
        .json(&CreateWebhookRequest {
            name: name.into(),
            secret: None,
        })
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "create failed: {}",
        resp.status()
    );
    resp.json().await.unwrap()
}

async fn webhook_post(
    server: &TestServer,
    token: &str,
    body: &WebhookMessageRequest,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!("/api/webhooks/{token}")))
        .json(body)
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
// create a webhook, post through its address, revoke it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webhook_create_post_and_revoke() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Deploy Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    // Alice creates a webhook; the address (token) comes back once.
    let hook = create_webhook(&server, &alice.token, srv.id, channel_id, "CI").await;
    assert_eq!(hook.name, "CI");
    assert_eq!(hook.channel_id, channel_id);
    assert_eq!(hook.server_id, srv.id);
    assert_eq!(hook.created_by, alice.user.id);
    assert!(!hook.revoked);
    let token = hook.token.clone().expect("token on create");
    assert!(!token.is_empty());

    // The list endpoint shows the webhook but never its token.
    let listed: Vec<Webhook> = reqwest::Client::new()
        .get(server.url(&format!(
            "/api/servers/{}/channels/{}/webhooks",
            srv.id, channel_id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, hook.id);
    assert!(listed[0].token.is_none(), "the token must not be listed");

    // A POST to the address posts into the channel, marked as a webhook.
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "build passed".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let message: Message = resp.json().await.unwrap();
    assert_eq!(message.content, "build passed");
    assert_eq!(message.channel_id, channel_id);
    assert_eq!(message.author_id, alice.user.id);
    assert_eq!(message.author_name, "CI", "shows the webhook's name");
    assert!(message.via_webhook, "marked as from a webhook");

    // The message appears in the channel history, still marked as a webhook.
    let history: serde_json::Value = reqwest::Client::new()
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
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["content"], "build passed");
    assert_eq!(messages[0]["author_name"], "CI");
    assert_eq!(messages[0]["via_webhook"], true);

    // Alice revokes the webhook.
    let revoked: Webhook = reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{}/webhooks/{}", srv.id, hook.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(revoked.revoked);

    // The revoked address is refused.
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "after revoke".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // A wrong address is refused (404, so the endpoint does not confirm tokens).
    let resp = webhook_post(
        &server,
        "not-a-real-token",
        &WebhookMessageRequest {
            content: "nope".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a webhook post is delivered live to the channel's members
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webhook_message_delivered_live() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Deploy Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    // Bob joins the server.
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

    let hook = create_webhook(&server, &alice.token, srv.id, channel_id, "GitHub").await;
    let token = hook.token.unwrap();

    // Bob connects over the WebSocket.
    let (mut ws, resp) = tokio_tungstenite::connect_async(server.ws_url(Some(&bob.token)))
        .await
        .expect("bob ws must connect");
    assert_eq!(resp.status().as_u16(), 101);
    let first = next_event(&mut ws).await;
    assert!(matches!(first, ServerEvent::Ready), "got {first:?}");

    // An external service posts through the webhook.
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "deploy finished".into(),
            username: Some("Deploy Bot".into()),
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    // Bob receives it live, marked as a webhook, under the post's display name.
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
            assert_eq!(message.content, "deploy finished");
            assert_eq!(message.author_name, "Deploy Bot");
            assert!(message.via_webhook);
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// GitHub events (ticket #36)
// ---------------------------------------------------------------------------

async fn github_post(
    server: &TestServer,
    token: &str,
    event: &str,
    body: String,
    signature: Option<&str>,
) -> reqwest::Response {
    let mut request = reqwest::Client::new()
        .post(server.url(&format!("/api/webhooks/{token}")))
        .header("content-type", "application/json")
        .header("x-github-event", event)
        .body(body);
    if let Some(signature) = signature {
        request = request.header("x-hub-signature-256", signature);
    }
    request.send().await.unwrap()
}

fn sign(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

async fn history_len(server: &TestServer, token: &str, server_id: Uuid, channel_id: Uuid) -> usize {
    let history: serde_json::Value = reqwest::Client::new()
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
    history["messages"].as_array().unwrap().len()
}

fn push_payload(commits: usize, subject: &str) -> String {
    let commits: Vec<_> = (0..commits)
        .map(|i| json!({"id": format!("{i}abcdef0123"), "message": format!("{subject} {i}\n\nbody")}))
        .collect();
    json!({
        "ref": "refs/heads/main",
        "compare": "https://github.com/octo/game/compare/a...b",
        "repository": {"full_name": "octo/game"},
        "sender": {"login": "mona"},
        "commits": commits,
    })
    .to_string()
}

#[tokio::test]
async fn github_events_post_readable_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Dev").await;
    let channel_id = server_detail(&server, &alice.token, srv.id).await.channels[0].id;
    let hook = create_webhook(&server, &alice.token, srv.id, channel_id, "GitHub").await;
    let token = hook.token.unwrap();

    // Unsupported events succeed and post nothing.
    for event in ["ping", "star"] {
        let resp = github_post(&server, &token, event, "{}".into(), None).await;
        assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    }
    assert_eq!(
        history_len(&server, &alice.token, srv.id, channel_id).await,
        0
    );

    let resp = github_post(&server, &token, "push", push_payload(2, "Fix"), None).await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let message: Message = resp.json().await.unwrap();
    assert_eq!(message.author_name, "GitHub");
    assert!(message.via_webhook);
    assert_eq!(
        message.content,
        "[octo/game] mona pushed 2 commits to main\n\
         https://github.com/octo/game/compare/a...b\n\
         • 0abcdef Fix 0\n\
         • 1abcdef Fix 1"
    );

    let pr = json!({
        "action": "closed",
        "repository": {"full_name": "octo/game"},
        "sender": {"login": "mona"},
        "pull_request": {
            "number": 7,
            "title": "Add jumping",
            "html_url": "https://github.com/octo/game/pull/7",
            "merged": true,
        },
    });
    let resp = github_post(&server, &token, "pull_request", pr.to_string(), None).await;
    let message: Message = resp.json().await.unwrap();
    assert_eq!(
        message.content,
        "[octo/game] mona merged pull request #7: Add jumping\nhttps://github.com/octo/game/pull/7"
    );

    let issue = json!({
        "action": "opened",
        "repository": {"full_name": "octo/game"},
        "sender": {"login": "hubot"},
        "issue": {
            "number": 8,
            "title": "Crash on start",
            "html_url": "https://github.com/octo/game/issues/8",
        },
    });
    let resp = github_post(&server, &token, "issues", issue.to_string(), None).await;
    let message: Message = resp.json().await.unwrap();
    assert_eq!(
        message.content,
        "[octo/game] hubot opened issue #8: Crash on start\nhttps://github.com/octo/game/issues/8"
    );

    // A large push (over the generic post's cap) is shortened, link intact.
    let big = push_payload(200, &"é".repeat(300));
    assert!(big.len() > 16 * 1024);
    let resp = github_post(&server, &token, "push", big, None).await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let message: Message = resp.json().await.unwrap();
    assert!(message.content.len() <= 2000);
    assert!(message.content.contains("/compare/a...b\n"));
    assert!(message.content.contains("… and 195 more"));

    // A supported event with an unreadable payload is refused.
    let resp = github_post(&server, &token, "push", "{}".into(), None).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        history_len(&server, &alice.token, srv.id, channel_id).await,
        4
    );

    server.stop().await;
}

#[tokio::test]
async fn webhook_secret_requires_a_valid_signature() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Dev").await;
    let channel_id = server_detail(&server, &alice.token, srv.id).await.channels[0].id;
    let hook: Webhook = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{channel_id}/webhooks",
            srv.id
        )))
        .bearer_auth(&alice.token)
        .json(&CreateWebhookRequest {
            name: "GitHub".into(),
            secret: Some("s3cret".into()),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = hook.token.unwrap();

    let body = push_payload(1, "Fix");
    let wrong = sign("other", &body);
    for signature in [None, Some(wrong.as_str()), Some("sha256=zz")] {
        for event in ["push", "ping"] {
            let resp = github_post(&server, &token, event, body.clone(), signature).await;
            assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
        }
    }
    // Leaving out the GitHub header does not get around the secret.
    let generic = WebhookMessageRequest {
        content: "unsigned".into(),
        username: None,
    };
    let resp = webhook_post(&server, &token, &generic).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        history_len(&server, &alice.token, srv.id, channel_id).await,
        0
    );

    let signature = sign("s3cret", &body);
    let resp = github_post(&server, &token, "push", body, Some(&signature)).await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        history_len(&server, &alice.token, srv.id, channel_id).await,
        1
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// permission enforcement
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webhook_requires_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Private").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    // Bob joins the server but holds no special permissions.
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

    let hooks_path = format!("/api/servers/{}/channels/{}/webhooks", srv.id, channel_id);

    // Bob cannot create a webhook.
    let resp = reqwest::Client::new()
        .post(server.url(&hooks_path))
        .bearer_auth(&bob.token)
        .json(&CreateWebhookRequest {
            name: "BobHook".into(),
            secret: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob cannot view the webhooks.
    let resp = reqwest::Client::new()
        .get(server.url(&hooks_path))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Unauthenticated callers get 401.
    let resp = reqwest::Client::new()
        .post(server.url(&hooks_path))
        .json(&CreateWebhookRequest {
            name: "x".into(),
            secret: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    let resp = reqwest::Client::new()
        .get(server.url(&hooks_path))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Alice creates a webhook; Bob cannot revoke it.
    let hook = create_webhook(&server, &alice.token, srv.id, channel_id, "AliceHook").await;
    let resp = reqwest::Client::new()
        .delete(server.url(&format!("/api/servers/{}/webhooks/{}", srv.id, hook.id)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // The webhook still works after the refused revoke.
    let resp = webhook_post(
        &server,
        &hook.token.unwrap(),
        &WebhookMessageRequest {
            content: "still works".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// size and rate limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webhook_size_and_rate_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Limits Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let hook = create_webhook(&server, &alice.token, srv.id, channel_id, "Limits").await;
    let token = hook.token.unwrap();

    // Empty content is refused.
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "   ".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // An over-long message is refused.
    let long = "x".repeat(2001);
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: long,
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // An over-long display name is refused.
    let long_name = "y".repeat(81);
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "ok".into(),
            username: Some(long_name),
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // A body larger than the cap is refused before parsing.
    let big = "z".repeat(20 * 1024);
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/webhooks/{token}")))
        .header("content-type", "application/json")
        .body(format!(r#"{{"content":"{}"}}"#, big))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    // Rate limit: a few posts per window, then refused.
    for i in 0..5 {
        let resp = webhook_post(
            &server,
            &token,
            &WebhookMessageRequest {
                content: format!("post {i}"),
                username: None,
            },
        )
        .await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::CREATED,
            "post {i} should be allowed"
        );
    }
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "one too many".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::TOO_MANY_REQUESTS,
        "the rate limit must refuse the excess"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a timed-out creator cannot post through their webhook
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webhook_post_refused_while_creator_timed_out() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Timeout Server").await;
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    // Bob joins the server.
    let invite: Invite = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let joined: ServerDetail = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(joined.server.id, srv.id);

    // Bob gets a role with Manage Webhooks and creates a webhook himself, so
    // the webhook's creator (the attributed author) is Bob.
    let role: carbonis_protocol::Role = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
        .bearer_auth(&alice.token)
        .json(&CreateRoleRequest {
            name: "Integrations".into(),
            permissions: Some(Permissions::MANAGE_WEBHOOKS),
            position: Some(1),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp: reqwest::Response = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&SetMemberRolesRequest {
            role_ids: vec![role.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let hook = create_webhook(&server, &bob.token, srv.id, channel_id, "CI").await;
    let token = hook.token.expect("creation returns the token");

    // Alice (the owner) times Bob out for 60 seconds.
    let resp = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&TimeoutMemberRequest {
            duration_secs: 60,
            reason: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // While Bob is timed out, his webhook post is refused: the message would
    // be attributed to him, so the timeout must apply (NFR-2).
    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "sneaky".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Once the timeout is removed, the webhook works again.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/members/{}/timeout",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let resp = webhook_post(
        &server,
        &token,
        &WebhookMessageRequest {
            content: "back online".into(),
            username: None,
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    server.stop().await;
}
