//! End-to-end tests for file attachments (ticket #21): upload, send, history,
//! download, the size limit, permission-checked downloads, non-ASCII file
//! names, and the transactional guarantees around linking attachments to a
//! message.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, CreateChannelRequest, ErrorBody, Invite, Message, MessagesResponse,
    RegisterRequest, SendMessageRequest, Server, ServerDetail, ServerEvent,
};
use carbonis_server::{routes, state::open_db, AppState, Hub};
use futures_util::StreamExt;
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// A running server with its own temporary database and upload directory.
struct TestServer {
    base_url: String,
    /// Kept alive so the temporary database and upload directory are not
    /// deleted while the server runs.
    _db_dir: TempDir,
    _upload_dir: TempDir,
}

impl TestServer {
    /// Start a server whose per-file upload limit is `max_upload_bytes`.
    async fn start_with_limit(max_upload_bytes: u64) -> TestServer {
        let db_dir = TempDir::new().unwrap();
        let upload_dir = TempDir::new().unwrap();
        let db_path = db_dir.path().join("test.db").to_str().unwrap().to_string();
        let db = open_db(&db_path).await.unwrap();
        let hub = Arc::new(Hub::default());
        let state = AppState::with_upload_config(db, hub, upload_dir.path(), max_upload_bytes);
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

    async fn start() -> TestServer {
        // A generous default limit; tests that exercise the limit start their
        // own server with a small one.
        TestServer::start_with_limit(10 * 1024 * 1024).await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn ws_url(&self, token: &str) -> String {
        let base = self.base_url.replacen("http://", "ws://", 1);
        format!("{base}/api/ws?token={token}")
    }

    async fn register(&self, email: &str, password: &str) -> AuthResponse {
        let client = reqwest::Client::new();
        client
            .post(self.url("/api/register"))
            .json(&RegisterRequest {
                email: email.into(),
                password: password.into(),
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
        let client = reqwest::Client::new();
        client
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

    async fn create_channel(&self, token: &str, server_id: Uuid, name: &str) -> Channel {
        let client = reqwest::Client::new();
        client
            .post(self.url(&format!("/api/servers/{server_id}/channels")))
            .bearer_auth(token)
            .json(&CreateChannelRequest {
                name: name.to_string(),
                kind: None,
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

    async fn invite(&self, token: &str, server_id: Uuid) -> Invite {
        let client = reqwest::Client::new();
        client
            .post(self.url(&format!("/api/servers/{server_id}/invites")))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn join(&self, token: &str, code: &str) -> ServerDetail {
        let client = reqwest::Client::new();
        client
            .post(self.url(&format!("/api/invites/{code}/join")))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// Upload `bytes` as a file named `filename` into a channel.
    async fn upload(
        &self,
        token: &str,
        server_id: Uuid,
        channel_id: Uuid,
        filename: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> reqwest::Result<carbonis_protocol::Attachment> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(content_type)
            .unwrap();
        let form = reqwest::multipart::Form::new().part("file", part);
        reqwest::Client::new()
            .post(self.url(&format!(
                "/api/servers/{server_id}/channels/{channel_id}/attachments"
            )))
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    async fn send_message(
        &self,
        token: &str,
        server_id: Uuid,
        channel_id: Uuid,
        content: &str,
        attachment_ids: Vec<Uuid>,
    ) -> reqwest::Result<Message> {
        reqwest::Client::new()
            .post(self.url(&format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages"
            )))
            .bearer_auth(token)
            .json(&SendMessageRequest {
                content: content.to_string(),
                reply_to: None,
                attachment_ids,
            })
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    async fn history(&self, token: &str, server_id: Uuid, channel_id: Uuid) -> MessagesResponse {
        reqwest::Client::new()
            .get(self.url(&format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages"
            )))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    /// Download an attachment, returning the raw response so tests can inspect
    /// the status and headers.
    async fn download_raw(
        &self,
        token: &str,
        attachment_id: Uuid,
    ) -> reqwest::Result<reqwest::Response> {
        reqwest::Client::new()
            .get(self.url(&format!("/api/attachments/{attachment_id}")))
            .bearer_auth(token)
            .send()
            .await
    }
}

/// Read the next WebSocket event, skipping any non-text frames.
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
// the full happy path
// ---------------------------------------------------------------------------

/// A member uploads a file, sends a message carrying its id, another member
/// sees it in history and downloads an identical copy.
#[tokio::test]
async fn upload_send_history_download_roundtrip() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    let bytes = b"hello attachment world".to_vec();
    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "note.txt",
            "text/plain",
            bytes.clone(),
        )
        .await
        .unwrap();
    assert_eq!(attachment.filename, "note.txt");
    assert_eq!(attachment.content_type, "text/plain");
    assert_eq!(attachment.size as usize, bytes.len());
    assert_eq!(attachment.message_id, None, "upload starts unattached");

    let message = server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "see this",
            vec![attachment.id],
        )
        .await
        .unwrap();
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].id, attachment.id);
    assert_eq!(message.attachments[0].message_id, Some(message.id));

    // Bob sees the message with its attachment in history.
    let history = server.history(&bob.token, srv.id, channel.id).await;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, "see this");
    assert_eq!(history.messages[0].attachments.len(), 1);
    assert_eq!(history.messages[0].attachments[0].id, attachment.id);
    assert_eq!(history.messages[0].attachments[0].filename, "note.txt");

    // Bob downloads an identical copy.
    let response = server
        .download_raw(&bob.token, attachment.id)
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain"
    );
    let disposition = response
        .headers()
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(disposition.contains("attachment"));
    assert!(disposition.contains("note.txt"));
    let downloaded = response.bytes().await.unwrap();
    assert_eq!(downloaded.as_ref(), bytes.as_slice());
}

/// A connected member receives the new message with its attachment details
/// over the WebSocket, without reloading.
#[tokio::test]
async fn websocket_receives_message_with_attachments() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    // Bob connects before the message is sent.
    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(
        matches!(first, ServerEvent::Ready),
        "expected Ready, got {first:?}"
    );

    let bytes = b"live file".to_vec();
    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "live.bin",
            "application/octet-stream",
            bytes,
        )
        .await
        .unwrap();
    server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "live",
            vec![attachment.id],
        )
        .await
        .unwrap();

    // Bob receives the message with its attachment details live.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("message not delivered within 1s");
    match received {
        ServerEvent::MessageCreated {
            channel_id: cid,
            message,
            ..
        } => {
            assert_eq!(cid, channel.id);
            assert_eq!(message.content, "live");
            assert_eq!(message.attachments.len(), 1);
            assert_eq!(message.attachments[0].id, attachment.id);
            assert_eq!(message.attachments[0].filename, "live.bin");
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// the size limit
// ---------------------------------------------------------------------------

/// A file over the configured size limit is rejected with HTTP 413 and an
/// error message.
#[tokio::test]
async fn oversized_upload_rejected_413() {
    // A 16-byte limit; the upload below is larger.
    let server = TestServer::start_with_limit(16).await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    let big = vec![b'x'; 64];
    let part = reqwest::multipart::Part::bytes(big)
        .file_name("big.bin")
        .mime_str("application/octet-stream")
        .unwrap();
    let form = reqwest::multipart::Form::new().part("file", part);
    let response = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/attachments",
            srv.id, channel.id
        )))
        .bearer_auth(&alice.token)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    let body: ErrorBody = response.json().await.unwrap();
    assert!(
        !body.error.is_empty(),
        "the 413 response must carry an error message"
    );
}

/// A file larger than both the per-file limit and the body-limit headroom must
/// still come back as the friendly JSON error, not a bare transport rejection.
/// The 1 MiB headroom on the axum body limit exists so `read_limited`'s
/// "file too large" error is the one the uploader sees; this pins that down for
/// a file big enough to matter.
#[tokio::test]
async fn oversized_upload_beyond_body_limit_still_friendly() {
    // 1 KiB per-file limit; the body limit is therefore 1 KiB + 1 MiB headroom.
    let server = TestServer::start_with_limit(1024).await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    // 1.5 MiB: past both the per-file limit and the 1 MiB body-limit headroom.
    let big = vec![b'x'; 1536 * 1024];
    let part = reqwest::multipart::Part::bytes(big)
        .file_name("huge.bin")
        .mime_str("application/octet-stream")
        .unwrap();
    let form = reqwest::multipart::Form::new().part("file", part);
    let response = reqwest::Client::new()
        .post(server.url(&format!(
            "/api/servers/{}/channels/{}/attachments",
            srv.id, channel.id
        )))
        .bearer_auth(&alice.token)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    // The body must parse as the shared JSON error shape, proving the friendly
    // error reached the client instead of a bare body-limit rejection.
    let body: ErrorBody = response.json().await.unwrap();
    assert!(
        !body.error.is_empty(),
        "the 413 response must carry an error message"
    );
}

// ---------------------------------------------------------------------------
// permission-checked downloads
// ---------------------------------------------------------------------------

/// A user without View Channel access cannot download the file, even with its
/// address: a non-member is refused, and so is an unauthenticated caller.
#[tokio::test]
async fn refused_downloads() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let carol = server.register("carol@example.com", "password789").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    let bytes = b"secret file".to_vec();
    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "secret.txt",
            "text/plain",
            bytes.clone(),
        )
        .await
        .unwrap();
    server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "secret",
            vec![attachment.id],
        )
        .await
        .unwrap();

    // A member who can see the channel may download it.
    let ok = server
        .download_raw(&bob.token, attachment.id)
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // A non-member is refused even though they know the attachment id.
    let denied = server
        .download_raw(&carol.token, attachment.id)
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    // An unauthenticated caller is refused too.
    let anon = reqwest::Client::new()
        .get(server.url(&format!("/api/attachments/{}", attachment.id)))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), reqwest::StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------
// non-ASCII file names
// ---------------------------------------------------------------------------

/// A non-ASCII file name downloads with an ASCII fallback plus the RFC 5987
/// form, and the bytes are identical.
#[tokio::test]
async fn nonascii_filename_download() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    for (name, expected_encoded) in [
        ("ü.txt", "%C3%BC.txt"),
        ("日本語.txt", "%E6%97%A5%E6%9C%AC%E8%AA%9E.txt"),
    ] {
        let bytes = format!("content of {name}").into_bytes();
        let attachment = server
            .upload(
                &alice.token,
                srv.id,
                channel.id,
                name,
                "text/plain",
                bytes.clone(),
            )
            .await
            .unwrap();
        server
            .send_message(
                &alice.token,
                srv.id,
                channel.id,
                "file",
                vec![attachment.id],
            )
            .await
            .unwrap();

        let response = server
            .download_raw(&alice.token, attachment.id)
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let disposition = response
            .headers()
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap();

        // The RFC 5987 form carries the real, percent-encoded name.
        assert!(
            disposition.contains(&format!("filename*=UTF-8''{expected_encoded}")),
            "missing RFC 5987 form in {disposition}"
        );
        // The plain filename parameter is present and pure ASCII.
        let plain = disposition
            .split("filename=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap();
        assert!(
            !plain.is_empty() && plain.is_ascii(),
            "ASCII fallback is not ASCII: {plain:?}"
        );

        let downloaded = response.bytes().await.unwrap();
        assert_eq!(downloaded.as_ref(), bytes.as_slice());
    }
}

// ---------------------------------------------------------------------------
// transactional guarantees around linking
// ---------------------------------------------------------------------------

/// Sending a message with a nonexistent attachment id is rejected, and the
/// message does not stay in history: the insert and the linking share one
/// transaction, so a rejected send leaves nothing behind. With several ids, a
/// failure must not leave some of them linked.
#[tokio::test]
async fn nonexistent_attachment_id_rolls_back_message() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    let missing = Uuid::new_v4();
    let err = server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "bad id msg",
            vec![missing],
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));

    // The rejected message must not appear in history.
    let history = server.history(&alice.token, srv.id, channel.id).await;
    assert!(
        history.messages.is_empty(),
        "the rejected message must not stay in history, got {:?}",
        history.messages
    );

    // With several ids where one is bad, none are linked and no message is
    // stored: a failure must not leave some of them linked.
    let good = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "good.txt",
            "text/plain",
            b"ok".to_vec(),
        )
        .await
        .unwrap();
    let err = server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "mixed",
            vec![good.id, missing],
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));

    let history = server.history(&alice.token, srv.id, channel.id).await;
    assert!(history.messages.is_empty());

    // The good upload was rolled back to unattached, so it can still be used.
    let message = server
        .send_message(&alice.token, srv.id, channel.id, "retry", vec![good.id])
        .await
        .unwrap();
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].id, good.id);
}

/// A user cannot attach another user's unsent upload: the uploader must be the
/// sender.
#[tokio::test]
async fn cannot_attach_another_users_upload() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    // Alice uploads a file but does not send it.
    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "alice.txt",
            "text/plain",
            b"alice".to_vec(),
        )
        .await
        .unwrap();

    // Bob tries to send a message carrying Alice's upload id.
    let err = server
        .send_message(
            &bob.token,
            srv.id,
            channel.id,
            "stolen",
            vec![attachment.id],
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.status(),
        Some(reqwest::StatusCode::BAD_REQUEST),
        "bob must not be able to attach alice's upload"
    );

    // No message was stored.
    let history = server.history(&bob.token, srv.id, channel.id).await;
    assert!(history.messages.is_empty());
}

/// An attachment that is already linked to a message cannot be linked again.
#[tokio::test]
async fn cannot_reuse_attached_upload() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "once.txt",
            "text/plain",
            b"once".to_vec(),
        )
        .await
        .unwrap();
    server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "first",
            vec![attachment.id],
        )
        .await
        .unwrap();

    // Trying to attach the same id to a second message is rejected.
    let err = server
        .send_message(
            &alice.token,
            srv.id,
            channel.id,
            "second",
            vec![attachment.id],
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));

    let history = server.history(&alice.token, srv.id, channel.id).await;
    assert_eq!(
        history.messages.len(),
        1,
        "only the first message is stored"
    );
}

/// A forum channel takes titled posts, not chat messages, so an upload there
/// could never be attached to anything and is refused.
#[tokio::test]
async fn upload_to_forum_channel_is_refused() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let forum: Channel = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&alice.token)
        .json(&json!({ "name": "topics", "kind": "forum" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let err = server
        .upload(
            &alice.token,
            srv.id,
            forum.id,
            "note.txt",
            "text/plain",
            b"nope".to_vec(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));
}

/// A member who does not meet the server's verification level cannot upload,
/// while the owner still can.
#[tokio::test]
async fn upload_respects_verification_level() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;
    reqwest::Client::new()
        .put(server.url(&format!("/api/servers/{}/verification", srv.id)))
        .bearer_auth(&alice.token)
        .json(&json!({ "level": "account_age", "duration_secs": 99999 }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let err = server
        .upload(
            &bob.token,
            srv.id,
            channel.id,
            "note.txt",
            "text/plain",
            b"nope".to_vec(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(reqwest::StatusCode::FORBIDDEN));

    server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "note.txt",
            "text/plain",
            b"fine".to_vec(),
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// messages with files and no text
// ---------------------------------------------------------------------------

/// A message may carry files with no text: other members see it live and can
/// download the file.
#[tokio::test]
async fn file_only_message_is_delivered_and_downloadable() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    let (mut ws, _resp) = tokio_tungstenite::connect_async(server.ws_url(&bob.token))
        .await
        .expect("bob ws");
    let first = next_event(&mut ws).await;
    assert!(
        matches!(first, ServerEvent::Ready),
        "expected Ready, got {first:?}"
    );

    let bytes = b"only a file".to_vec();
    let attachment = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "only.txt",
            "text/plain",
            bytes.clone(),
        )
        .await
        .unwrap();
    let message = server
        .send_message(&alice.token, srv.id, channel.id, "", vec![attachment.id])
        .await
        .expect("a file-only message must be accepted");
    assert_eq!(message.content, "");
    assert_eq!(message.attachments.len(), 1);

    // Bob gets it live.
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), next_event(&mut ws))
        .await
        .expect("file-only message not delivered within 1s");
    match received {
        ServerEvent::MessageCreated { message, .. } => {
            assert_eq!(message.content, "");
            assert_eq!(message.attachments.len(), 1);
            assert_eq!(message.attachments[0].id, attachment.id);
        }
        other => panic!("expected MessageCreated, got {other:?}"),
    }

    // It is in history and Bob can download the file.
    let history = server.history(&bob.token, srv.id, channel.id).await;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, "");
    let response = server
        .download_raw(&bob.token, attachment.id)
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), bytes.as_slice());
}

/// A message with neither text nor files is refused and nothing is stored,
/// including whitespace-only text.
#[tokio::test]
async fn empty_message_without_files_is_rejected() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;

    for text in ["", "   "] {
        let err = server
            .send_message(&alice.token, srv.id, channel.id, text, vec![])
            .await
            .unwrap_err();
        assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));
    }

    let history = server.history(&alice.token, srv.id, channel.id).await;
    assert!(history.messages.is_empty());
}

/// A file-only send with an unknown, already-used or another user's attachment
/// id is rejected and stores no message.
#[tokio::test]
async fn file_only_send_with_invalid_attachment_stores_nothing() {
    let server = TestServer::start().await;
    let alice = server.register("alice@example.com", "password123").await;
    let bob = server.register("bob@example.com", "password456").await;
    let srv = server.create_server(&alice.token, "Uploads").await;
    let channel = server.create_channel(&alice.token, srv.id, "files").await;
    let invite = server.invite(&alice.token, srv.id).await;
    server.join(&bob.token, &invite.code).await;

    // An upload Alice sends legitimately, so its id is now used.
    let used = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "used.txt",
            "text/plain",
            b"u".to_vec(),
        )
        .await
        .unwrap();
    server
        .send_message(&alice.token, srv.id, channel.id, "first", vec![used.id])
        .await
        .unwrap();
    // An upload Alice has not sent yet, for Bob to try to take.
    let theirs = server
        .upload(
            &alice.token,
            srv.id,
            channel.id,
            "theirs.txt",
            "text/plain",
            b"t".to_vec(),
        )
        .await
        .unwrap();

    let cases = [
        ("unknown", Uuid::new_v4(), alice.token.clone()),
        ("already used", used.id, alice.token.clone()),
        ("another user's", theirs.id, bob.token.clone()),
    ];
    for (label, id, token) in cases {
        let err = server
            .send_message(&token, srv.id, channel.id, "", vec![id])
            .await
            .unwrap_err();
        assert_eq!(
            err.status(),
            Some(reqwest::StatusCode::BAD_REQUEST),
            "{label} attachment must be refused"
        );
    }

    // Only the legitimate first message is stored.
    let history = server.history(&alice.token, srv.id, channel.id).await;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, "first");
}
