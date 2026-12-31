//! End-to-end tests for member onboarding (ticket #32): the owner creates
//! questions whose options grant roles, a new member answers them on joining
//! and receives the chosen roles, and roles with management or moderation
//! permissions cannot be granted this way.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, CompleteOnboardingRequest, CreateChannelRequest,
    CreateOnboardingOptionRequest, CreateOnboardingQuestionRequest, CreateRoleRequest,
    CreateServerRequest, Invite, OnboardingAnswer, OnboardingStatus, Permissions, RegisterRequest,
    Server, ServerDetail, ServerEvent, UpdateRoleRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use futures_util::StreamExt;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/events.rs)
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
        let app = routes::router(state.clone());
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

/// Join `token`'s user to `server_id` using `code`.
async fn join_with_invite(server: &TestServer, token: &str, code: &str) {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", code)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "join failed: {}", resp.status());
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

async fn create_role(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    name: &str,
) -> carbonis_protocol::Role {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions: Some(Permissions::default()),
            position: Some(1),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn create_channel(server: &TestServer, token: &str, server_id: Uuid, name: &str) -> Channel {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/channels")))
        .bearer_auth(token)
        .json(&CreateChannelRequest {
            name: name.into(),
            kind: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn get_onboarding(server: &TestServer, token: &str, server_id: Uuid) -> OnboardingStatus {
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}/onboarding")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn create_question(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    body: CreateOnboardingQuestionRequest,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/onboarding")))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn complete_onboarding(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    body: CompleteOnboardingRequest,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/onboarding/complete")))
        .bearer_auth(token)
        .json(&body)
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
// the owner can create a question with options that each grant a role
// ---------------------------------------------------------------------------

#[tokio::test]
async fn owner_creates_question_with_role_options() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Create two roles that onboarding can grant.
    let gamer_role = create_role(&server, &alice.token, srv.id, "Gamer").await;
    let artist_role = create_role(&server, &alice.token, srv.id, "Artist").await;

    // Create a question with two options, each granting a role.
    let resp = create_question(
        &server,
        &alice.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![
                CreateOnboardingOptionRequest {
                    label: "Minecraft".into(),
                    role_id: gamer_role.id,
                },
                CreateOnboardingOptionRequest {
                    label: "Fortnite".into(),
                    role_id: artist_role.id,
                },
            ],
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    let question: carbonis_protocol::OnboardingQuestion = resp.json().await.unwrap();
    assert_eq!(question.prompt, "Which game do you play?");
    assert_eq!(question.options.len(), 2);
    assert_eq!(question.options[0].label, "Minecraft");
    assert_eq!(question.options[0].role_id, gamer_role.id);
    assert_eq!(question.options[1].label, "Fortnite");
    assert_eq!(question.options[1].role_id, artist_role.id);

    // The question shows up in the onboarding status.
    let status = get_onboarding(&server, &alice.token, srv.id).await;
    assert!(!status.completed);
    assert_eq!(status.questions.len(), 1);
    assert_eq!(status.questions[0].id, question.id);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a new member is shown the questions on joining and gets the chosen roles
// ---------------------------------------------------------------------------

#[tokio::test]
async fn new_member_answers_questions_and_gets_roles() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Create a role that onboarding can grant.
    let gamer_role = create_role(&server, &alice.token, srv.id, "Gamer").await;

    // Create a question with one option granting the role.
    let question: carbonis_protocol::OnboardingQuestion = create_question(
        &server,
        &alice.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![CreateOnboardingOptionRequest {
                label: "Minecraft".into(),
                role_id: gamer_role.id,
            }],
        },
    )
    .await
    .json()
    .await
    .unwrap();

    // Bob joins the server.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    // Bob sees the onboarding questions.
    let status = get_onboarding(&server, &bob.token, srv.id).await;
    assert!(!status.completed);
    assert_eq!(status.questions.len(), 1);
    assert_eq!(status.questions[0].id, question.id);

    // Bob answers the question.
    let resp = complete_onboarding(
        &server,
        &bob.token,
        srv.id,
        CompleteOnboardingRequest {
            answers: vec![OnboardingAnswer {
                question_id: question.id,
                option_id: question.options[0].id,
            }],
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // Bob now has the role.
    let detail = server_detail(&server, &bob.token, srv.id).await;
    let bob_member = detail
        .members
        .iter()
        .find(|m| m.user_id == bob.user.id)
        .unwrap();
    assert!(bob_member.role_ids.contains(&gamer_role.id));

    // Bob's onboarding is now marked as completed.
    let status = get_onboarding(&server, &bob.token, srv.id).await;
    assert!(status.completed);

    // Bob cannot complete onboarding again.
    let resp = complete_onboarding(
        &server,
        &bob.token,
        srv.id,
        CompleteOnboardingRequest {
            answers: vec![OnboardingAnswer {
                question_id: question.id,
                option_id: question.options[0].id,
            }],
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// channels unlocked by those roles appear immediately
// ---------------------------------------------------------------------------

#[tokio::test]
async fn member_roles_updated_is_broadcast_on_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Create a role that onboarding can grant.
    let gamer_role = create_role(&server, &alice.token, srv.id, "Gamer").await;

    // Create a question with one option granting the role.
    let question: carbonis_protocol::OnboardingQuestion = create_question(
        &server,
        &alice.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![CreateOnboardingOptionRequest {
                label: "Minecraft".into(),
                role_id: gamer_role.id,
            }],
        },
    )
    .await
    .json()
    .await
    .unwrap();

    // Bob joins the server.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    // Alice connects to the WebSocket to listen for the broadcast.
    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(Some(&alice.token)))
        .await
        .expect("ws connect");

    // Skip the Ready event that is sent on connection.
    let ready = next_event(&mut ws).await;
    assert!(matches!(ready, ServerEvent::Ready));

    // Bob completes onboarding.
    let resp = complete_onboarding(
        &server,
        &bob.token,
        srv.id,
        CompleteOnboardingRequest {
            answers: vec![OnboardingAnswer {
                question_id: question.id,
                option_id: question.options[0].id,
            }],
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // Alice receives the MemberRolesUpdated event with Bob's new roles.
    let event = next_event(&mut ws).await;
    match event {
        ServerEvent::MemberRolesUpdated {
            server_id,
            user_id,
            role_ids,
        } => {
            assert_eq!(server_id, srv.id);
            assert_eq!(user_id, bob.user.id);
            assert!(role_ids.contains(&gamer_role.id));
        }
        _ => panic!("expected MemberRolesUpdated, got {:?}", event),
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a channel gated by a role appears right after onboarding grants it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn role_gated_channel_appears_after_onboarding() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
    let server = TestServer::start(&db_path).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // A plain role onboarding can grant, and a channel gated to it.
    let gamer_role = create_role(&server, &alice.token, srv.id, "Gamer").await;
    let gated = create_channel(&server, &alice.token, srv.id, "gamer-talk").await;

    // The owner sets up a question whose answer grants the role.
    create_question(
        &server,
        &alice.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![CreateOnboardingOptionRequest {
                label: "I play games".into(),
                role_id: gamer_role.id,
            }],
        },
    )
    .await;

    // The @everyone role loses View Channel, so the gated channel is hidden
    // from members who do not hold the Gamer role.
    let detail = server_detail(&server, &alice.token, srv.id).await;
    let everyone = detail
        .roles
        .iter()
        .find(|r| r.managed)
        .expect("@everyone role");
    let resp = reqwest::Client::new()
        .patch(server.url(&format!("/api/servers/{}/roles/{}", srv.id, everyone.id)))
        .bearer_auth(&alice.token)
        .json(&UpdateRoleRequest {
            name: None,
            permissions: Some(Permissions(
                Permissions::DEFAULT.bits() & !Permissions::VIEW_CHANNEL.bits(),
            )),
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // Allow the Gamer role to see the gated channel (per-channel override).
    let db = open_db(&db_path).await.expect("open db");
    sqlx::query(
        "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny) VALUES (?, ?, ?, 0)",
    )
    .bind(gated.id.to_string())
    .bind(gamer_role.id.to_string())
    .bind(Permissions::VIEW_CHANNEL.bits() as i64)
    .execute(&db)
    .await
    .expect("insert override");

    // Bob joins and sees the server, but the gated channel is not there yet.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;
    let detail = server_detail(&server, &bob.token, srv.id).await;
    assert!(
        !detail.channels.iter().any(|c| c.id == gated.id),
        "the gated channel must be hidden before onboarding"
    );

    // Bob completes onboarding and gets the Gamer role.
    let status = get_onboarding(&server, &bob.token, srv.id).await;
    let question = status.questions.first().expect("question");
    let option = question.options.first().expect("option");
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/onboarding/complete", srv.id)))
        .bearer_auth(&bob.token)
        .json(&CompleteOnboardingRequest {
            answers: vec![OnboardingAnswer {
                question_id: question.id,
                option_id: option.id,
            }],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    // The gated channel appears right away.
    let detail = server_detail(&server, &bob.token, srv.id).await;
    assert!(
        detail.channels.iter().any(|c| c.id == gated.id),
        "the gated channel must appear after onboarding grants the role"
    );

    server.stop().await;
}

// ---------------------------------------------------------------------------
// a role with management or moderation permissions cannot be granted
// ---------------------------------------------------------------------------

#[tokio::test]
async fn privileged_role_cannot_be_granted() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Every management or moderation permission marks a role as privileged,
    // and onboarding must refuse all of them.
    let privileged = [
        ("Moderator", Permissions::MANAGE_ROLES),
        ("Kicker", Permissions::KICK_MEMBERS),
        ("Banner", Permissions::BAN_MEMBERS),
        ("Automod", Permissions::MANAGE_AUTOMOD),
    ];

    for (name, permissions) in privileged {
        // Create a role carrying the privileged permission.
        let resp = reqwest::Client::new()
            .post(server.url(&format!("/api/servers/{}/roles", srv.id)))
            .bearer_auth(&alice.token)
            .json(&CreateRoleRequest {
                name: name.into(),
                permissions: Some(permissions),
                position: Some(1),
            })
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let role: carbonis_protocol::Role = resp.json().await.unwrap();

        // Try to create a question with an option granting the privileged role.
        let resp = create_question(
            &server,
            &alice.token,
            srv.id,
            CreateOnboardingQuestionRequest {
                prompt: format!("Are you a {name}?"),
                options: vec![CreateOnboardingOptionRequest {
                    label: "Yes".into(),
                    role_id: role.id,
                }],
            },
        )
        .await;
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "a role with {permissions:?} must not be grantable"
        );

        // The error message explains why.
        let body: serde_json::Value = resp.json().await.unwrap();
        let error_msg = body.get("error").and_then(|e| e.as_str()).unwrap_or("");
        assert!(
            error_msg.contains("management or moderation"),
            "error should mention management or moderation: {}",
            error_msg
        );
    }

    server.stop().await;
}

// ---------------------------------------------------------------------------
// only members with MANAGE_ROLES can create or delete questions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_permitted_members_can_manage_questions() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Bob joins but holds no special permissions.
    let invite = create_invite(&server, &alice.token, srv.id).await;
    join_with_invite(&server, &bob.token, &invite.code).await;

    // Create a role for the question.
    let gamer_role = create_role(&server, &alice.token, srv.id, "Gamer").await;

    // Bob cannot create a question.
    let resp = create_question(
        &server,
        &bob.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![CreateOnboardingOptionRequest {
                label: "Minecraft".into(),
                role_id: gamer_role.id,
            }],
        },
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Alice creates a question.
    let question: carbonis_protocol::OnboardingQuestion = create_question(
        &server,
        &alice.token,
        srv.id,
        CreateOnboardingQuestionRequest {
            prompt: "Which game do you play?".into(),
            options: vec![CreateOnboardingOptionRequest {
                label: "Minecraft".into(),
                role_id: gamer_role.id,
            }],
        },
    )
    .await
    .json()
    .await
    .unwrap();

    // Bob cannot delete the question.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/onboarding/{}",
            srv.id, question.id
        )))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Alice can delete the question.
    let resp = reqwest::Client::new()
        .delete(server.url(&format!(
            "/api/servers/{}/onboarding/{}",
            srv.id, question.id
        )))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);

    // The question is gone.
    let status = get_onboarding(&server, &alice.token, srv.id).await;
    assert!(status.questions.is_empty());

    server.stop().await;
}

// ---------------------------------------------------------------------------
// unauthenticated callers are refused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn onboarding_requires_authentication() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let srv = create_server(&server, &alice.token, "Onboarding").await;

    // Unauthenticated callers cannot get the onboarding status.
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{}/onboarding", srv.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Unauthenticated callers cannot create a question.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/onboarding", srv.id)))
        .json(&CreateOnboardingQuestionRequest {
            prompt: "Test".into(),
            options: vec![],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Unauthenticated callers cannot complete onboarding.
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/onboarding/complete", srv.id)))
        .json(&CompleteOnboardingRequest { answers: vec![] })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}
