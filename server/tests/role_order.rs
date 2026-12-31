//! Reordering roles (ticket #41): one request moves a role exactly one step,
//! also when two roles share a position. A role manager may not move a role to
//! or above their own highest role, and a refused move changes nothing. The
//! managed `@everyone` role stays at the bottom. The new order survives a
//! restart.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateRoleRequest, CreateServerRequest, ErrorBody, Invite, MoveRoleRequest,
    Permissions, RegisterRequest, Role, Server, SetMemberRolesRequest,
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

async fn register(server: &TestServer, email: &str) -> AuthResponse {
    let resp = reqwest::Client::new()
        .post(server.url("/api/register"))
        .json(&RegisterRequest {
            email: email.into(),
            password: "password123".into(),
            username: None,
        })
        .send()
        .await
        .expect("register request");
    assert!(resp.status().is_success(), "register failed");
    resp.json().await.expect("register body")
}

async fn create_server(server: &TestServer, token: &str) -> Server {
    let resp = reqwest::Client::new()
        .post(server.url("/api/servers"))
        .bearer_auth(token)
        .json(&CreateServerRequest {
            name: "Order".into(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn join(server: &TestServer, owner_token: &str, server_id: Uuid, member_token: &str) {
    let invite: Invite = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/invites")))
        .bearer_auth(owner_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(member_token)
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
    position: i64,
    permissions: Option<Permissions>,
) -> Role {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions,
            position: Some(position),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    resp.json().await.unwrap()
}

async fn list_roles(server: &TestServer, token: &str, server_id: Uuid) -> Vec<Role> {
    reqwest::Client::new()
        .get(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Names in display order: `@everyone` last, the rest by position then name.
fn display_names(mut roles: Vec<Role>) -> Vec<String> {
    roles.sort_by(|a, b| {
        a.managed
            .cmp(&b.managed)
            .then_with(|| b.position.cmp(&a.position))
            .then_with(|| a.name.cmp(&b.name))
    });
    roles.into_iter().map(|r| r.name).collect()
}

async fn move_role(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    role_id: Uuid,
    up: bool,
) -> reqwest::Response {
    reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles/{role_id}/move")))
        .bearer_auth(token)
        .json(&MoveRoleRequest { up })
        .send()
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn move_is_one_step_even_with_tied_positions() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
    let server = TestServer::start(&path).await;

    let alice = register(&server, "alice@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    create_role(&server, &alice.token, srv.id, "Alpha", 5, None).await;
    let b = create_role(&server, &alice.token, srv.id, "Beta", 5, None).await;
    let c = create_role(&server, &alice.token, srv.id, "Gamma", 3, None).await;

    let before = display_names(list_roles(&server, &alice.token, srv.id).await);
    assert_eq!(before, ["Alpha", "Beta", "Gamma", "@everyone"]);

    // Beta shares Alpha's position: moving it up must put it above Alpha.
    let resp = move_role(&server, &alice.token, srv.id, b.id, true).await;
    assert!(resp.status().is_success());
    let order = display_names(list_roles(&server, &alice.token, srv.id).await);
    assert_eq!(order, ["Beta", "Alpha", "Gamma", "@everyone"]);

    // Beta is now at the top: up is refused, nothing changes.
    let resp = move_role(&server, &alice.token, srv.id, b.id, true).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        display_names(list_roles(&server, &alice.token, srv.id).await),
        order
    );

    // Gamma moves down past @everyone is refused; moving Alpha down one step.
    let resp = move_role(&server, &alice.token, srv.id, c.id, false).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let resp = move_role(&server, &alice.token, srv.id, c.id, true).await;
    assert!(resp.status().is_success());
    let order = display_names(list_roles(&server, &alice.token, srv.id).await);
    assert_eq!(order, ["Beta", "Gamma", "Alpha", "@everyone"]);

    // The managed role cannot be moved in either direction.
    let everyone = list_roles(&server, &alice.token, srv.id)
        .await
        .into_iter()
        .find(|r| r.managed)
        .unwrap();
    let resp = move_role(&server, &alice.token, srv.id, everyone.id, true).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let resp = move_role(&server, &alice.token, srv.id, everyone.id, false).await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Restart on the same database: the order is kept.
    server.stop().await;
    let server = TestServer::start(&path).await;
    let order = display_names(list_roles(&server, &alice.token, srv.id).await);
    assert_eq!(order, ["Beta", "Gamma", "Alpha", "@everyone"]);
    server.stop().await;
}

#[tokio::test]
async fn role_manager_cannot_move_a_role_onto_their_highest() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com").await;
    let bob = register(&server, "bob@example.com").await;
    let srv = create_server(&server, &alice.token).await;
    join(&server, &alice.token, srv.id, &bob.token).await;

    let top = create_role(&server, &alice.token, srv.id, "Top", 10, None).await;
    let manager = create_role(
        &server,
        &alice.token,
        srv.id,
        "Manager",
        5,
        Some(Permissions::MANAGE_ROLES),
    )
    .await;
    let mid = create_role(&server, &alice.token, srv.id, "Mid", 4, None).await;
    let low = create_role(&server, &alice.token, srv.id, "Low", 2, None).await;

    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            srv.id, bob.user.id
        )))
        .bearer_auth(&alice.token)
        .json(&SetMemberRolesRequest {
            role_ids: vec![manager.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());

    let before = display_names(list_roles(&server, &bob.token, srv.id).await);
    assert_eq!(before, ["Top", "Manager", "Mid", "Low", "@everyone"]);

    // Mid up would land next to Manager, Bob's highest role: refused, and the
    // list is untouched (no half-done swap).
    let resp = move_role(&server, &bob.token, srv.id, mid.id, true).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let body: ErrorBody = resp.json().await.unwrap();
    assert!(body.error.contains("Manager"), "got: {}", body.error);
    assert_eq!(
        display_names(list_roles(&server, &bob.token, srv.id).await),
        before
    );

    // Top is above Bob's highest role and cannot be moved by Bob at all.
    let resp = move_role(&server, &bob.token, srv.id, top.id, false).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Low up past Mid is inside Bob's range and is allowed.
    let resp = move_role(&server, &bob.token, srv.id, low.id, true).await;
    assert!(resp.status().is_success());
    assert_eq!(
        display_names(list_roles(&server, &alice.token, srv.id).await),
        ["Top", "Manager", "Low", "Mid", "@everyone"]
    );

    // Moving Low up again would put it at Manager's level, Bob's highest:
    // refused, the list is unchanged.
    let before = display_names(list_roles(&server, &bob.token, srv.id).await);
    let resp = move_role(&server, &bob.token, srv.id, low.id, true).await;
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(
        display_names(list_roles(&server, &bob.token, srv.id).await),
        before
    );
    server.stop().await;
}
