//! End-to-end tests for the moderation audit log (ticket #24): every timeout,
//! timeout removal, ban and unban is listed with actor, target, time and
//! reason; the log survives a restart; and only holders of View Audit Log may
//! read it.

use std::sync::Arc;

use carbonis_protocol::{
    AuditLogResponse, AuthResponse, CreateRoleRequest, CreateServerRequest, Invite,
    ModerationAction, ModerationRequest, Permissions, RegisterRequest, Role, Server,
    SetMemberRolesRequest, TimeoutMemberRequest,
};
use carbonis_server::{
    auth::now_ms,
    routes,
    state::{open_db, AppState, Hub},
};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use uuid::Uuid;

struct TestServer {
    base_url: String,
    shutdown: tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(db_path: &str) -> Self {
        let db = open_db(db_path).await.expect("open db");
        let app = routes::router(AppState::new(db, Arc::new(Hub::default())));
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

    async fn stop(self) {
        let _ = self.shutdown.send(());
        let _ = self.handle.await;
    }

    async fn send(
        &self,
        method: Method,
        token: &str,
        path: &str,
        body: Value,
    ) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{}", self.base_url, path))
            .bearer_auth(token);
        if !body.is_null() {
            request = request.json(&body);
        }
        request.send().await.unwrap()
    }

    async fn status(&self, method: Method, token: &str, path: &str, body: Value) -> StatusCode {
        self.send(method, token, path, body).await.status()
    }

    async fn fetch<T: DeserializeOwned>(
        &self,
        method: Method,
        token: &str,
        path: &str,
        body: Value,
    ) -> T {
        let response = self.send(method, token, path, body).await;
        assert!(response.status().is_success(), "{}", response.status());
        response.json().await.unwrap()
    }

    async fn register(&self, email: &str) -> AuthResponse {
        let body = json!(RegisterRequest {
            email: email.into(),
            password: "password123".into(),
            username: None,
        });
        self.fetch(Method::POST, "", "/api/register", body).await
    }

    async fn audit_log(&self, token: &str, server_id: Uuid) -> AuditLogResponse {
        let path = format!("/api/servers/{server_id}/audit-log");
        self.fetch(Method::GET, token, &path, Value::Null).await
    }

    async fn give_role(&self, token: &str, server_id: Uuid, user_id: Uuid, bits: Permissions) {
        let body = json!(CreateRoleRequest {
            name: format!("role {}", bits.0),
            permissions: Some(bits),
            position: None,
        });
        let path = format!("/api/servers/{server_id}/roles");
        let role: Role = self.fetch(Method::POST, token, &path, body).await;
        let path = format!("/api/servers/{server_id}/members/{user_id}/roles");
        let body = json!(SetMemberRolesRequest {
            role_ids: vec![role.id]
        });
        let status = self.status(Method::PUT, token, &path, body).await;
        assert!(status.is_success());
    }
}

/// A server owner, and a member who joined their server.
async fn setup(server: &TestServer) -> (AuthResponse, AuthResponse, Uuid) {
    let alice = server.register("alice@example.com").await;
    let bob = server.register("bob@example.com").await;
    let body = json!(CreateServerRequest {
        name: "Game".into()
    });
    let game: Server = server
        .fetch(Method::POST, &alice.token, "/api/servers", body)
        .await;
    let path = format!("/api/servers/{}/invites", game.id);
    let invite: Invite = server
        .fetch(Method::POST, &alice.token, &path, Value::Null)
        .await;
    let path = format!("/api/invites/{}/join", invite.code);
    let status = server
        .status(Method::POST, &bob.token, &path, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    (alice, bob, game.id)
}

fn why(reason: &str) -> Value {
    json!(ModerationRequest {
        reason: Some(reason.into())
    })
}

fn timeout(reason: Option<&str>) -> Value {
    json!(TimeoutMemberRequest {
        duration_secs: 60,
        reason: reason.map(Into::into),
    })
}

#[tokio::test]
async fn actions_are_logged_and_survive_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db");
    let db = db_path.to_str().unwrap();
    let server = TestServer::start(db).await;
    let (alice, bob, id) = setup(&server).await;
    let t = &alice.token;
    let mute = format!("/api/servers/{id}/members/{}/timeout", bob.user.id);
    let ban = format!("/api/servers/{id}/bans/{}", bob.user.id);
    let started = now_ms();

    let status = server
        .status(Method::POST, t, &mute, timeout(Some("  spam ")))
        .await;
    assert_eq!(status, StatusCode::OK);
    let status = server
        .status(Method::DELETE, t, &mute, why("apologised"))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // Nothing is running any more, so ending it again is not an action.
    let status = server.status(Method::DELETE, t, &mute, why("again")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // No body and a blank reason both mean "no reason".
    let status = server.status(Method::POST, t, &ban, Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let status = server.status(Method::DELETE, t, &ban, why("   ")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // A refused action leaves no entry.
    let status = server.status(Method::DELETE, t, &ban, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let log = server.audit_log(t, id).await;
    assert!(!log.has_more);
    let got: Vec<_> = log
        .entries
        .iter()
        .map(|e| (e.action, e.reason.as_deref()))
        .collect();
    assert_eq!(
        got,
        [
            (ModerationAction::Unban, None),
            (ModerationAction::Ban, None),
            (ModerationAction::TimeoutRemoval, Some("apologised")),
            (ModerationAction::Timeout, Some("spam")),
        ]
    );
    for entry in &log.entries {
        assert_eq!(entry.actor_id, alice.user.id);
        assert_eq!(entry.actor_name, alice.user.username);
        assert_eq!(entry.target_id, bob.user.id);
        assert_eq!(entry.target_name, bob.user.username);
        assert!((started..=now_ms()).contains(&entry.created_at));
    }

    server.stop().await;
    let server = TestServer::start(db).await;
    assert_eq!(server.audit_log(t, id).await.entries, log.entries);
    server.stop().await;
}

#[tokio::test]
async fn only_holders_of_view_audit_log_may_read_it() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, id) = setup(&server).await;
    let outsider = server.register("eve@example.com").await;
    let path = format!("/api/servers/{id}/audit-log");

    for token in [&bob.token, &outsider.token] {
        let status = server.status(Method::GET, token, &path, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let status = server
        .status(Method::GET, "nonsense", &path, Value::Null)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Moderating does not by itself allow reading the log.
    let moderate = Permissions::TIMEOUT_MEMBERS.union(Permissions::BAN_MEMBERS);
    server
        .give_role(&alice.token, id, bob.user.id, moderate)
        .await;
    let status = server
        .status(Method::GET, &bob.token, &path, Value::Null)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    server
        .give_role(&alice.token, id, bob.user.id, Permissions::VIEW_AUDIT_LOG)
        .await;
    assert!(server.audit_log(&bob.token, id).await.entries.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn long_reasons_are_refused_and_the_log_is_paged() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;
    let (alice, bob, id) = setup(&server).await;
    let t = &alice.token;
    let mute = format!("/api/servers/{id}/members/{}/timeout", bob.user.id);

    let long = "x".repeat(513);
    let status = server
        .status(Method::POST, t, &mute, timeout(Some(&long)))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(server.audit_log(t, id).await.entries.is_empty());

    for _ in 0..51 {
        let status = server.status(Method::POST, t, &mute, timeout(None)).await;
        assert_eq!(status, StatusCode::OK);
    }
    let first = server.audit_log(t, id).await;
    assert_eq!(first.entries.len(), 50);
    assert!(first.has_more);
    let path = format!(
        "/api/servers/{id}/audit-log?before={}",
        first.entries[49].id
    );
    let older: AuditLogResponse = server.fetch(Method::GET, t, &path, Value::Null).await;
    assert_eq!(older.entries.len(), 1);
    assert!(!older.has_more);
    server.stop().await;
}
