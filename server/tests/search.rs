//! End-to-end tests for message search (ticket #6): FTS5 over channels and
//! DMs, permission filtering (NFR-2), and query safety with quotes and
//! operators.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, CreateServerRequest, Invite, RegisterRequest, SearchHit, SearchPlace,
    SendMessageRequest, Server, StartDmRequest,
};
use carbonis_server::{
    routes,
    state::{open_db, AppState, Hub},
};
use uuid::Uuid;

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
    assert!(resp.status().is_success());
    resp.json().await.expect("register body")
}

async fn search(server: &TestServer, token: &str, q: &str) -> Vec<SearchHit> {
    let client = reqwest::Client::new();
    let resp = client
        .get(server.url(&format!("/api/search?q={}", urlencode(q))))
        .bearer_auth(token)
        .send()
        .await
        .expect("search request");
    assert!(resp.status().is_success(), "search failed: {resp:?}");
    resp.json().await.expect("search body")
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn post_message(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    content: &str,
) {
    let client = reqwest::Client::new();
    let resp = client
        .post(server.url(&format!(
            "/api/servers/{server_id}/channels/{channel_id}/messages"
        )))
        .bearer_auth(token)
        .json(&SendMessageRequest {
            content: content.into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .expect("post message");
    assert!(resp.status().is_success());
}

#[tokio::test]
async fn search_finds_channel_and_dm_messages_and_filters_by_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let bob = register(&server, "bob@example.com", "password123").await;
    let carol = register(&server, "carol@example.com", "password123").await;

    // Alice creates a server and posts a searchable message.
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest {
            name: "Search".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json::<carbonis_protocol::ServerDetail>()
        .await
        .unwrap()
        .channels
        .into_iter()
        .find(|c| c.name == "general")
        .unwrap();
    post_message(
        &server,
        &alice.token,
        srv.id,
        general.id,
        "the pineapple recipe",
    )
    .await;

    // Bob joins via invite and can find it.
    let invite: Invite = client
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&bob.token)
        .send()
        .await
        .unwrap();
    let hits = search(&server, &bob.token, "pineapple").await;
    assert_eq!(hits.len(), 1, "bob should find the message");
    assert_eq!(hits[0].content, "the pineapple recipe");
    assert_eq!(hits[0].author_name, "alice");
    match &hits[0].place {
        SearchPlace::Channel {
            server_id,
            channel_id,
            channel_name,
            ..
        } => {
            assert_eq!(*server_id, srv.id);
            assert_eq!(*channel_id, general.id);
            assert_eq!(channel_name, "general");
        }
        other => panic!("expected a channel place, got {other:?}"),
    }

    // Carol is not a member: the message never appears for her.
    let hits = search(&server, &carol.token, "pineapple").await;
    assert!(hits.is_empty(), "non-member must not see hits");

    // A DM message is searchable by its participants only.
    let conv = client
        .post(server.url("/api/conversations/dm"))
        .bearer_auth(&alice.token)
        .json(&StartDmRequest {
            user_id: bob.user.id,
        })
        .send()
        .await
        .unwrap()
        .json::<carbonis_protocol::Conversation>()
        .await
        .unwrap();
    client
        .post(server.url(&format!("/api/conversations/{}/messages", conv.id)))
        .bearer_auth(&alice.token)
        .json(&SendMessageRequest {
            content: "watermelon sugar".into(),
            reply_to: None,
            attachment_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    let hits = search(&server, &bob.token, "watermelon").await;
    assert_eq!(hits.len(), 1, "bob should find the DM");
    match &hits[0].place {
        SearchPlace::Dm {
            conversation_id,
            with_username,
        } => {
            assert_eq!(*conversation_id, conv.id);
            assert_eq!(with_username, "alice");
        }
        other => panic!("expected a DM place, got {other:?}"),
    }
    let hits = search(&server, &carol.token, "watermelon").await;
    assert!(hits.is_empty(), "non-participant must not see DM hits");

    server.stop().await;
}

#[tokio::test]
async fn search_query_with_quotes_and_operators_does_not_error() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest { name: "Ops".into() })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json::<carbonis_protocol::ServerDetail>()
        .await
        .unwrap()
        .channels
        .into_iter()
        .find(|c| c.name == "general")
        .unwrap();
    post_message(&server, &alice.token, srv.id, general.id, "hello world").await;

    // Unbalanced quotes, FTS5 operators and wildcards: all must return 200.
    for q in [
        "\"hello",
        "hello\"",
        "hello AND world",
        "hello OR",
        "NEAR(hello world)",
        "hel*",
        "-hello",
        "col:umn",
        "^hello",
        "\"\"",
    ] {
        let resp = client
            .get(server.url(&format!("/api/search?q={}", urlencode(q))))
            .bearer_auth(&alice.token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "query {q:?} failed: {resp:?}");
    }

    // A plain word still matches.
    let hits = search(&server, &alice.token, "hello").await;
    assert_eq!(hits.len(), 1);

    server.stop().await;
}

#[tokio::test]
async fn search_requires_authentication() {
    let tmp = tempfile::tempdir().unwrap();
    let server = TestServer::start(tmp.path().join("carbonis.db").to_str().unwrap()).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(server.url("/api/search?q=hello"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    server.stop().await;
}

#[tokio::test]
async fn search_index_stays_correct_on_delete() {
    // The FTS5 index is maintained by triggers; deleting a message must
    // remove it from the index. There is no delete-message API yet, so this
    // checks the index directly through the database.
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("carbonis.db").to_str().unwrap().to_string();
    let server = TestServer::start(&db_path).await;

    let alice = register(&server, "alice@example.com", "password123").await;
    let client = reqwest::Client::new();
    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&alice.token)
        .json(&CreateServerRequest { name: "Del".into() })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let general = client
        .get(server.url(&format!("/api/servers/{}", srv.id)))
        .bearer_auth(&alice.token)
        .send()
        .await
        .unwrap()
        .json::<carbonis_protocol::ServerDetail>()
        .await
        .unwrap()
        .channels
        .into_iter()
        .find(|c| c.name == "general")
        .unwrap();
    post_message(&server, &alice.token, srv.id, general.id, "temporary mango").await;
    assert_eq!(search(&server, &alice.token, "mango").await.len(), 1);

    // Delete the message straight from the database; the trigger must keep
    // the FTS index in sync.
    let db = open_db(&db_path).await.unwrap();
    sqlx::query("DELETE FROM messages")
        .execute(&db)
        .await
        .unwrap();
    drop(db);

    let hits = search(&server, &alice.token, "mango").await;
    assert!(hits.is_empty(), "deleted message must not be searchable");

    server.stop().await;
}
