//! End-to-end tests for profile pictures and server icons (ticket #69): the
//! accepted formats, the refusals, who may set and view a picture, removal,
//! and the live events that tell connected members about a change.

use std::{sync::Arc, time::Duration};

use carbonis_protocol::{
    AuthResponse, CreateRoleRequest, Invite, Permissions, RegisterRequest, Role, Server,
    ServerDetail, ServerEvent, SetMemberRolesRequest,
};
use carbonis_server::{routes, state::open_db, AppState, Hub};
use futures_util::{Stream, StreamExt};
use reqwest::{
    multipart::{Form, Part},
    Method, StatusCode,
};
use serde_json::json;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

/// The default picture limit, 2 MiB.
const DEFAULT_LIMIT: u64 = 2 * 1024 * 1024;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// A running server with its own temporary database and storage directory.
struct TestServer {
    base_url: String,
    _db_dir: TempDir,
    _upload_dir: TempDir,
}

impl TestServer {
    /// Start a server whose picture size limit is `max_avatar_bytes`.
    async fn start(max_avatar_bytes: u64) -> TestServer {
        let db_dir = TempDir::new().unwrap();
        let upload_dir = TempDir::new().unwrap();
        let db_path = db_dir.path().join("test.db").to_str().unwrap().to_string();
        let db = open_db(&db_path).await.unwrap();
        let mut state = AppState::with_upload_config(
            db,
            Arc::new(Hub::default()),
            upload_dir.path(),
            10 * 1024 * 1024,
        );
        state.max_avatar_bytes = max_avatar_bytes;
        let app = routes::router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        TestServer {
            base_url: format!("http://{addr}"),
            _db_dir: db_dir,
            _upload_dir: upload_dir,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn ws_url(&self, token: &str) -> String {
        let base = self.base_url.replacen("http://", "ws://", 1);
        format!("{base}/api/ws?token={token}")
    }

    async fn register(&self, email: &str) -> AuthResponse {
        reqwest::Client::new()
            .post(self.url("/api/register"))
            .json(&RegisterRequest {
                email: email.into(),
                password: "correct horse".into(),
                username: None,
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn create_server(&self, token: &str, name: &str) -> Server {
        reqwest::Client::new()
            .post(self.url("/api/servers"))
            .bearer_auth(token)
            .json(&json!({ "name": name }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// The owner creates an invite and `joiner` joins with it.
    async fn join(&self, owner_token: &str, joiner_token: &str, server_id: Uuid) {
        let invite: Invite = reqwest::Client::new()
            .post(self.url(&format!("/api/servers/{server_id}/invites")))
            .bearer_auth(owner_token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let resp = reqwest::Client::new()
            .post(self.url(&format!("/api/invites/{}/join", invite.code)))
            .bearer_auth(joiner_token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "join failed: {}", resp.status());
    }

    /// Send a picture as the multipart field `file`.
    async fn send_picture(
        &self,
        method: Method,
        path: &str,
        token: &str,
        bytes: Vec<u8>,
        filename: &str,
        mime: &str,
    ) -> reqwest::Response {
        let part = Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(mime)
            .unwrap();
        reqwest::Client::new()
            .request(method, self.url(path))
            .bearer_auth(token)
            .multipart(Form::new().part("file", part))
            .send()
            .await
            .unwrap()
    }

    async fn get(&self, token: &str, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }

    async fn delete(&self, token: &str, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .delete(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }
}

/// A PNG-signature file of `len` bytes.
fn png(len: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(len, 7);
    bytes
}

/// Read events until one satisfies `pred` (other events, such as `Ready`, are
/// skipped). Fails if none arrives within two seconds.
async fn wait_for<S, E>(ws: &mut S, pred: impl Fn(&ServerEvent) -> bool) -> ServerEvent
where
    S: Stream<Item = Result<Message, E>> + Unpin,
    E: std::fmt::Debug,
{
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("event not delivered within 2s")
            .expect("socket closed")
            .expect("bad frame");
        if let Message::Text(text) = frame {
            let event: ServerEvent = serde_json::from_str(&text).expect("event json");
            if pred(&event) {
                return event;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn picture_is_shown_to_members_live_and_hidden_from_strangers() {
    let server = TestServer::start(DEFAULT_LIMIT).await;
    let alice = server.register("alice@example.com").await;
    let bob = server.register("bob@example.com").await;
    let carol = server.register("carol@example.com").await;
    let guild = server.create_server(&alice.token, "Guild").await;
    server.join(&alice.token, &bob.token, guild.id).await;

    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");

    let picture = png(300 * 1024);
    let resp = server
        .send_picture(
            Method::PUT,
            "/api/me/avatar",
            &alice.token,
            picture.clone(),
            "me.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Bob, who shares a server with Alice, hears about it without reconnecting.
    let alice_id = alice.user.id;
    let event = wait_for(
        &mut ws,
        |e| matches!(e, ServerEvent::UserAvatarUpdated { user_id, .. } if *user_id == alice_id),
    )
    .await;
    match event {
        ServerEvent::UserAvatarUpdated {
            avatar_url: Some(url),
            ..
        } => assert!(url.starts_with(&format!("/api/users/{alice_id}/avatar?v="))),
        other => panic!("expected the new picture, got {other:?}"),
    }

    // Bob can fetch the bytes with their stored content type.
    let resp = server
        .get(&bob.token, &format!("/api/users/{alice_id}/avatar"))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "image/png");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), picture.as_slice());

    // The picture is in the member list of the shared server.
    let detail: ServerDetail = server
        .get(&bob.token, &format!("/api/servers/{}", guild.id))
        .await
        .json()
        .await
        .unwrap();
    let alice_member = detail
        .members
        .iter()
        .find(|m| m.user_id == alice_id)
        .expect("alice is a member");
    assert!(alice_member.avatar_url.is_some());

    // Carol shares no server with Alice: she gets no picture.
    let resp = server
        .get(&carol.token, &format!("/api/users/{alice_id}/avatar"))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn refused_pictures_leave_the_current_one_in_place() {
    let server = TestServer::start(1000).await;
    let alice = server.register("alice@example.com").await;
    let current = png(300);
    let resp = server
        .send_picture(
            Method::PUT,
            "/api/me/avatar",
            &alice.token,
            current.clone(),
            "ok.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // A GIF, and a text file renamed to .png, are refused by their bytes.
    let mut gif = b"GIF89a".to_vec();
    gif.resize(200, 0);
    let text = b"this is just a text file".to_vec();
    for (bytes, name) in [(gif, "anim.png"), (text, "note.png")] {
        let resp = server
            .send_picture(
                Method::PUT,
                "/api/me/avatar",
                &alice.token,
                bytes,
                name,
                "image/png",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name} accepted");
    }

    // Over the limit: refused, and the message names the limit.
    let resp = server
        .send_picture(
            Method::PUT,
            "/api/me/avatar",
            &alice.token,
            png(5000),
            "big.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("1000"),
        "size message does not name the limit: {body}"
    );

    // The picture did not change.
    let resp = server
        .get(
            &alice.token,
            &format!("/api/users/{}/avatar", alice.user.id),
        )
        .await;
    assert_eq!(resp.bytes().await.unwrap().as_ref(), current.as_slice());
}

#[tokio::test]
async fn jpeg_and_webp_are_accepted_by_their_magic_bytes() {
    let server = TestServer::start(DEFAULT_LIMIT).await;
    let alice = server.register("alice@example.com").await;
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
    jpeg.resize(100, 1);
    let mut webp = b"RIFF\x20\x00\x00\x00WEBPVP8 ".to_vec();
    webp.resize(100, 1);
    for (bytes, name, mime, expected) in [
        (jpeg, "a.jpg", "image/jpeg", "image/jpeg"),
        (webp, "b.webp", "image/webp", "image/webp"),
    ] {
        let resp = server
            .send_picture(
                Method::PUT,
                "/api/me/avatar",
                &alice.token,
                bytes,
                name,
                mime,
            )
            .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = server
            .get(
                &alice.token,
                &format!("/api/users/{}/avatar", alice.user.id),
            )
            .await;
        assert_eq!(resp.headers()["content-type"], expected);
    }
}

#[tokio::test]
async fn removing_a_picture_brings_initials_back_for_members() {
    let server = TestServer::start(DEFAULT_LIMIT).await;
    let alice = server.register("alice@example.com").await;
    let bob = server.register("bob@example.com").await;
    let guild = server.create_server(&alice.token, "Guild").await;
    server.join(&alice.token, &bob.token, guild.id).await;
    let alice_id = alice.user.id;

    let resp = server
        .send_picture(
            Method::PUT,
            "/api/me/avatar",
            &alice.token,
            png(200),
            "me.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    let resp = server.delete(&alice.token, "/api/me/avatar").await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let event = wait_for(
        &mut ws,
        |e| matches!(e, ServerEvent::UserAvatarUpdated { user_id, .. } if *user_id == alice_id),
    )
    .await;
    assert!(matches!(
        event,
        ServerEvent::UserAvatarUpdated {
            avatar_url: None,
            ..
        }
    ));
    let resp = server
        .get(&bob.token, &format!("/api/users/{alice_id}/avatar"))
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_the_owner_sets_the_server_icon_and_members_see_it_live() {
    let server = TestServer::start(DEFAULT_LIMIT).await;
    let alice = server.register("alice@example.com").await;
    let bob = server.register("bob@example.com").await;
    let carol = server.register("carol@example.com").await;
    let guild = server.create_server(&alice.token, "Guild").await;
    server.join(&alice.token, &bob.token, guild.id).await;
    let icon_path = format!("/api/servers/{}/icon", guild.id);

    let (mut ws, _) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");

    // A member who is not the owner, and a stranger, are refused.
    for token in [&bob.token, &carol.token] {
        let resp = server
            .send_picture(
                Method::PUT,
                &icon_path,
                token,
                png(200),
                "icon.png",
                "image/png",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
    let resp = server.get(&alice.token, &icon_path).await;
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "icon changed by a non-owner"
    );

    // The owner sets it; members see it live and can fetch it.
    let icon = png(400);
    let resp = server
        .send_picture(
            Method::PUT,
            &icon_path,
            &alice.token,
            icon.clone(),
            "icon.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let guild_id = guild.id;
    let event = wait_for(
        &mut ws,
        |e| matches!(e, ServerEvent::ServerIconUpdated { server_id, .. } if *server_id == guild_id),
    )
    .await;
    assert!(matches!(
        event,
        ServerEvent::ServerIconUpdated {
            icon_url: Some(_),
            ..
        }
    ));
    let resp = server.get(&bob.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "image/png");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), icon.as_slice());

    // A stranger may not view the icon.
    let resp = server.get(&carol.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Only the owner removes it; then the initials come back.
    let resp = server.delete(&bob.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = server.delete(&alice.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let event = wait_for(
        &mut ws,
        |e| matches!(e, ServerEvent::ServerIconUpdated { server_id, .. } if *server_id == guild_id),
    )
    .await;
    assert!(matches!(
        event,
        ServerEvent::ServerIconUpdated { icon_url: None, .. }
    ));
    let resp = server.get(&bob.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// Give `member` a role with `permissions` on `server_id` (owner's token).
async fn grant_role(
    server: &TestServer,
    owner_token: &str,
    member_token_user: Uuid,
    server_id: Uuid,
    name: &str,
    permissions: Permissions,
) {
    let role: Role = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/roles")))
        .bearer_auth(owner_token)
        .json(&CreateRoleRequest {
            name: name.into(),
            permissions: Some(permissions),
            position: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .put(server.url(&format!(
            "/api/servers/{server_id}/members/{member_token_user}/roles"
        )))
        .bearer_auth(owner_token)
        .json(&SetMemberRolesRequest {
            role_ids: vec![role.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "role assignment failed");
}

#[tokio::test]
async fn roles_never_grant_the_server_icon() {
    let server = TestServer::start(DEFAULT_LIMIT).await;
    let alice = server.register("alice@example.com").await;
    let bob = server.register("bob@example.com").await;
    let carol = server.register("carol@example.com").await;
    let guild = server.create_server(&alice.token, "Guild").await;
    server.join(&alice.token, &bob.token, guild.id).await;
    server.join(&alice.token, &carol.token, guild.id).await;
    grant_role(
        &server,
        &alice.token,
        bob.user.id,
        guild.id,
        "Manager",
        Permissions::MANAGE_SERVER,
    )
    .await;
    grant_role(
        &server,
        &alice.token,
        carol.user.id,
        guild.id,
        "Admin",
        Permissions::ADMINISTRATOR,
    )
    .await;
    let icon_path = format!("/api/servers/{}/icon", guild.id);

    // The owner's icon is in place before the members try to change it.
    let icon = png(300);
    let resp = server
        .send_picture(
            Method::PUT,
            &icon_path,
            &alice.token,
            icon.clone(),
            "icon.png",
            "image/png",
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // A MANAGE_SERVER holder and an ADMINISTRATOR holder are refused, both for
    // upload and removal.
    for token in [&bob.token, &carol.token] {
        let resp = server
            .send_picture(
                Method::PUT,
                &icon_path,
                token,
                png(200),
                "icon.png",
                "image/png",
            )
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "upload not refused");
        let resp = server.delete(token, &icon_path).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "removal not refused");
    }

    // The icon did not change.
    let resp = server.get(&alice.token, &icon_path).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), icon.as_slice());
}
