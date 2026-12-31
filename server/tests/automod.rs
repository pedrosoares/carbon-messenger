//! End-to-end tests for AutoMod message filters (ticket #13): a server owner
//! or a permitted moderator configures automatic filters; a message matching a
//! filter is blocked before it is stored or delivered and the author is told
//! why; exempt roles are not filtered; and users without the permission cannot
//! change the rules.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, AutoModRule, AutoModRuleKind, CreateAutoModRuleRequest, CreateRoleRequest,
    CreateServerRequest, ErrorBody, Invite, Permissions, RegisterRequest, Role, SendMessageRequest,
    Server, ServerDetail, SetMemberRolesRequest, UpdateAutoModRuleRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers (same shape as tests/timeouts.rs)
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

async fn create_role(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    name: &str,
    permissions: Option<Permissions>,
) -> Role {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions,
            position: None,
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn set_member_roles(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    user_id: Uuid,
    role_ids: Vec<Uuid>,
) {
    let resp = reqwest::Client::new()
        .put(server.url(&format!("/api/servers/{server_id}/members/{user_id}/roles")))
        .bearer_auth(token)
        .json(&SetMemberRolesRequest { role_ids })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

fn messages_path(server_id: Uuid, channel_id: Uuid) -> String {
    format!(
        "/api/servers/{}/channels/{}/messages",
        server_id, channel_id
    )
}

fn automod_path(server_id: Uuid) -> String {
    format!("/api/servers/{server_id}/automod")
}

fn automod_rule_path(server_id: Uuid, rule_id: Uuid) -> String {
    format!("/api/servers/{server_id}/automod/{rule_id}")
}

/// Post a message, returning the status and (when the body is JSON) the error
/// body, so a test can check the author was told why.
async fn post_message(
    server: &TestServer,
    token: &str,
    path: &str,
    content: &str,
) -> (reqwest::StatusCode, Option<ErrorBody>) {
    let resp = reqwest::Client::new()
        .post(server.url(path))
        .bearer_auth(token)
        .json(&SendMessageRequest {
            content: content.into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.json::<ErrorBody>().await.ok();
    (status, body)
}

async fn create_rule(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    body: CreateAutoModRuleRequest,
) -> AutoModRule {
    let resp = reqwest::Client::new()
        .post(server.url(&automod_path(server_id)))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "create rule failed");
    resp.json().await.unwrap()
}

async fn list_rules(server: &TestServer, token: &str, server_id: Uuid) -> Vec<AutoModRule> {
    let resp = reqwest::Client::new()
        .get(server.url(&automod_path(server_id)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn update_rule(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    rule_id: Uuid,
    body: UpdateAutoModRuleRequest,
) -> AutoModRule {
    let resp = reqwest::Client::new()
        .patch(server.url(&automod_rule_path(server_id, rule_id)))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "update rule failed");
    resp.json().await.unwrap()
}

async fn message_contents(server: &TestServer, token: &str, path: &str) -> Vec<String> {
    let resp = reqwest::Client::new()
        .get(server.url(path))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let page: carbonis_protocol::MessagesResponse = resp.json().await.unwrap();
    page.messages.into_iter().map(|m| m.content).collect()
}

/// Set up a server with an owner (Alice), a moderator (Bob, holding
/// `MANAGE_AUTOMOD`) and two plain members (Carol and Dave).
struct Fixture {
    server_id: Uuid,
    channel_id: Uuid,
    alice: AuthResponse,
    bob: AuthResponse,
    carol: AuthResponse,
    dave: AuthResponse,
}

async fn setup(server: &TestServer) -> Fixture {
    let alice = register(server, "alice@example.com", "password123").await;
    let bob = register(server, "bob@example.com", "password123").await;
    let carol = register(server, "carol@example.com", "password123").await;
    let dave = register(server, "dave@example.com", "password123").await;

    let srv = create_server(server, &alice.token, "AutoMod").await;
    let detail = server_detail(server, &alice.token, srv.id).await;
    let channel_id = detail.channels[0].id;

    let invite = create_invite(server, &alice.token, srv.id).await;
    join(server, &bob.token, &invite.code).await;
    join(server, &carol.token, &invite.code).await;
    join(server, &dave.token, &invite.code).await;

    // A moderator role that can manage AutoMod.
    let mod_role = create_role(
        server,
        &alice.token,
        srv.id,
        "Moderator",
        Some(Permissions::MANAGE_AUTOMOD),
    )
    .await;
    set_member_roles(server, &alice.token, srv.id, bob.user.id, vec![mod_role.id]).await;

    Fixture {
        server_id: srv.id,
        channel_id,
        alice,
        bob,
        carol,
        dave,
    }
}

// ---------------------------------------------------------------------------
// a blocked word stops the message and tells the author why
// ---------------------------------------------------------------------------

#[tokio::test]
async fn blocked_word_blocks_message_and_tells_author() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Alice (owner) blocks the word "spam".
    let rule = create_rule(
        &server,
        &fx.alice.token,
        fx.server_id,
        CreateAutoModRuleRequest {
            kind: AutoModRuleKind::BlockedWord,
            pattern: Some("spam".into()),
            max_messages: None,
            window_secs: None,
            exempt_role_ids: vec![],
        },
    )
    .await;
    assert_eq!(rule.kind, AutoModRuleKind::BlockedWord);
    assert!(rule.enabled);

    // The rule shows up in the server's rule list.
    let rules = list_rules(&server, &fx.alice.token, fx.server_id).await;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].id, rule.id);

    // Carol posts a message with the blocked word: refused with 403 and told
    // why, by direct API call.
    let (status, body) = post_message(&server, &fx.carol.token, &path, "buy spam now").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    let err = body.expect("error body").error;
    assert!(
        err.to_lowercase().contains("blocked"),
        "author must be told why, got: {err}"
    );

    // The blocked message is not stored.
    let contents = message_contents(&server, &fx.carol.token, &path).await;
    assert!(
        !contents.iter().any(|c| c.contains("spam")),
        "blocked message must not be stored"
    );

    // A message without the blocked word goes through.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "hello there").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let contents = message_contents(&server, &fx.carol.token, &path).await;
    assert!(contents.iter().any(|c| c == "hello there"));

    server.stop().await;
}

// ---------------------------------------------------------------------------
// link blocking can be turned on and off
// ---------------------------------------------------------------------------

#[tokio::test]
async fn link_blocking_can_be_toggled() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Bob (moderator) turns on link blocking.
    let rule = create_rule(
        &server,
        &fx.bob.token,
        fx.server_id,
        CreateAutoModRuleRequest {
            kind: AutoModRuleKind::BlockLinks,
            pattern: None,
            max_messages: None,
            window_secs: None,
            exempt_role_ids: vec![],
        },
    )
    .await;
    assert_eq!(rule.kind, AutoModRuleKind::BlockLinks);

    // A message with a link is blocked.
    let (status, body) =
        post_message(&server, &fx.carol.token, &path, "see https://example.com").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    assert!(body.unwrap().error.to_lowercase().contains("blocked"));

    // A message without a link goes through.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "no link here").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    // Turning the rule off lets links through again.
    update_rule(
        &server,
        &fx.bob.token,
        fx.server_id,
        rule.id,
        UpdateAutoModRuleRequest {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await;
    let (status, _) =
        post_message(&server, &fx.carol.token, &path, "now https://example.com").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// the rate limit can be turned on and off
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rate_limit_can_be_toggled() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // Alice turns on a rate limit: at most 2 messages per 60 seconds.
    let rule = create_rule(
        &server,
        &fx.alice.token,
        fx.server_id,
        CreateAutoModRuleRequest {
            kind: AutoModRuleKind::RateLimit,
            pattern: None,
            max_messages: Some(2),
            window_secs: Some(60),
            exempt_role_ids: vec![],
        },
    )
    .await;
    assert_eq!(rule.kind, AutoModRuleKind::RateLimit);

    // The first two messages go through.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "one").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);
    let (status, _) = post_message(&server, &fx.carol.token, &path, "two").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    // The third is rate limited and the author is told why.
    let (status, body) = post_message(&server, &fx.carol.token, &path, "three").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
    let err = body.unwrap().error;
    assert!(
        err.to_lowercase().contains("quickly") || err.to_lowercase().contains("wait"),
        "author must be told why, got: {err}"
    );

    // Turning the rule off lets Carol post again.
    update_rule(
        &server,
        &fx.alice.token,
        fx.server_id,
        rule.id,
        UpdateAutoModRuleRequest {
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await;
    let (status, _) = post_message(&server, &fx.carol.token, &path, "four").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// exempt roles are not filtered
// ---------------------------------------------------------------------------

#[tokio::test]
async fn exempt_roles_are_not_filtered() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;
    let path = messages_path(fx.server_id, fx.channel_id);

    // A "Trusted" role, held by Carol only.
    let trusted = create_role(&server, &fx.alice.token, fx.server_id, "Trusted", None).await;
    set_member_roles(
        &server,
        &fx.alice.token,
        fx.server_id,
        fx.carol.user.id,
        vec![trusted.id],
    )
    .await;

    // Block the word "spam", exempting the Trusted role.
    create_rule(
        &server,
        &fx.alice.token,
        fx.server_id,
        CreateAutoModRuleRequest {
            kind: AutoModRuleKind::BlockedWord,
            pattern: Some("spam".into()),
            max_messages: None,
            window_secs: None,
            exempt_role_ids: vec![trusted.id],
        },
    )
    .await;

    // Carol (Trusted) is exempt: her message with the blocked word goes through.
    let (status, _) = post_message(&server, &fx.carol.token, &path, "spam for carol").await;
    assert_eq!(status, reqwest::StatusCode::CREATED);

    // Dave (no Trusted role) is filtered: his message is blocked.
    let (status, _) = post_message(&server, &fx.dave.token, &path, "spam for dave").await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);

    server.stop().await;
}

// ---------------------------------------------------------------------------
// users without the permission cannot change the rules
// ---------------------------------------------------------------------------

#[tokio::test]
async fn users_without_permission_cannot_change_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let fx = setup(&server).await;

    let body = CreateAutoModRuleRequest {
        kind: AutoModRuleKind::BlockedWord,
        pattern: Some("spam".into()),
        max_messages: None,
        window_secs: None,
        exempt_role_ids: vec![],
    };

    // Carol (plain member) cannot create a rule.
    let resp = reqwest::Client::new()
        .post(server.url(&automod_path(fx.server_id)))
        .bearer_auth(&fx.carol.token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob (moderator with MANAGE_AUTOMOD) can.
    let resp = reqwest::Client::new()
        .post(server.url(&automod_path(fx.server_id)))
        .bearer_auth(&fx.bob.token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let rule: AutoModRule = resp.json().await.unwrap();

    // Carol cannot edit or delete Bob's rule.
    let resp = reqwest::Client::new()
        .patch(server.url(&automod_rule_path(fx.server_id, rule.id)))
        .bearer_auth(&fx.carol.token)
        .json(&UpdateAutoModRuleRequest {
            enabled: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = reqwest::Client::new()
        .delete(server.url(&automod_rule_path(fx.server_id, rule.id)))
        .bearer_auth(&fx.carol.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Bob can delete his own rule.
    let resp = reqwest::Client::new()
        .delete(server.url(&automod_rule_path(fx.server_id, rule.id)))
        .bearer_auth(&fx.bob.token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    server.stop().await;
}
