//! End-to-end tests for searching forum posts (ticket #62): post titles, post
//! text and replies are found, a hit opens its post, and a user who cannot
//! view the forum gets nothing from it (NFR-2).

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateForumPostRequest,
    CreateServerRequest, ForumPost, Invite, Permissions, RegisterRequest, SearchHit, SearchPlace,
    Server,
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
    assert!(resp.status().is_success());
    resp.json().await.expect("register body")
}

/// A database path in its own directory. Dropping the `TempDir` removes the
/// database together with its `-wal` and `-shm` files.
fn temp_db(name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::Builder::new()
        .prefix(&format!("carbonis-search-forum-{name}-"))
        .tempdir()
        .unwrap();
    let path = dir.path().join("carbonis.db").to_str().unwrap().to_string();
    (dir, path)
}

async fn search(server: &TestServer, token: &str, q: &str) -> Vec<SearchHit> {
    let resp = reqwest::Client::new()
        .get(server.url(&format!("/api/search?q={q}")))
        .bearer_auth(token)
        .send()
        .await
        .expect("search request");
    assert!(resp.status().is_success(), "search failed: {resp:?}");
    resp.json().await.expect("search body")
}

/// Deny `permission` to @everyone on one channel (written to the database,
/// as the forum tests do: there is no override API yet).
async fn deny_on_channel(
    db_path: &str,
    server_id: Uuid,
    channel_id: Uuid,
    permission: Permissions,
) {
    let db = open_db(db_path).await.unwrap();
    sqlx::query(
        "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny)
         SELECT ?, id, 0, ? FROM roles WHERE server_id = ? AND managed = 1
         ON CONFLICT(channel_id, role_id) DO UPDATE
         SET deny = channel_role_overrides.deny | excluded.deny",
    )
    .bind(channel_id.to_string())
    .bind(permission.bits() as i64)
    .bind(server_id.to_string())
    .execute(&db)
    .await
    .unwrap();
}

fn post_place(hit: &SearchHit) -> (Uuid, String) {
    match &hit.place {
        SearchPlace::Post {
            post_id,
            post_title,
            ..
        } => (*post_id, post_title.clone()),
        other => panic!("expected a post place, got {other:?}"),
    }
}

#[tokio::test]
async fn forum_post_titles_text_and_replies_are_searchable_by_viewers_only() {
    let (_tmp, db_path) = temp_db("viewers");
    let server = TestServer::start(&db_path).await;
    let owner = register(&server, "owner@example.com").await;
    let guest = register(&server, "guest@example.com").await;
    let outsider = register(&server, "outsider@example.com").await;
    let client = reqwest::Client::new();

    let srv: Server = client
        .post(server.url("/api/servers"))
        .bearer_auth(&owner.token)
        .json(&CreateServerRequest {
            name: "Games".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let invite: Invite = client
        .post(server.url(&format!("/api/servers/{}/invites", srv.id)))
        .bearer_auth(&owner.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    client
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(&guest.token)
        .send()
        .await
        .unwrap();
    let forum: Channel = client
        .post(server.url(&format!("/api/servers/{}/channels", srv.id)))
        .bearer_auth(&owner.token)
        .json(&CreateChannelRequest {
            name: "ideas".into(),
            kind: Some(ChannelKind::Forum),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let posts_url = server.url(&format!(
        "/api/servers/{}/channels/{}/posts",
        srv.id, forum.id
    ));
    let post: ForumPost = client
        .post(&posts_url)
        .bearer_auth(&owner.token)
        .json(&CreateForumPostRequest {
            title: "Zebra crossing plans".into(),
            content: "buy oat milk".into(),
            tag_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reply = client
        .post(format!("{posts_url}/{}/messages", post.id))
        .bearer_auth(&owner.token)
        .json(&CreateForumPostRequest {
            title: String::new(),
            content: "remember the pineapple".into(),
            tag_ids: Vec::new(),
        })
        .send()
        .await
        .unwrap();
    assert!(reply.status().is_success());

    // A word from the title finds the post, with its forum and title.
    let hits = search(&server, &guest.token, "zebra").await;
    assert_eq!(hits.len(), 1, "title word must find the post");
    assert_eq!(
        hits[0].id, post.message_id,
        "opens the post's first message"
    );
    assert_eq!(hits[0].content, "buy oat milk");
    assert_eq!(hits[0].author_name, "owner");
    let (post_id, title) = post_place(&hits[0]);
    assert_eq!(post_id, post.id);
    assert_eq!(title, "Zebra crossing plans");
    match &hits[0].place {
        SearchPlace::Post {
            server_id,
            channel_id,
            channel_name,
            ..
        } => {
            assert_eq!(*server_id, srv.id);
            assert_eq!(*channel_id, forum.id);
            assert_eq!(channel_name, "ideas");
        }
        other => panic!("expected a post place, got {other:?}"),
    }

    // A word from the post's text finds the same post once.
    let hits = search(&server, &guest.token, "oat").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(post_place(&hits[0]).0, post.id);

    // A word from a reply finds the post the reply belongs to.
    let hits = search(&server, &guest.token, "pineapple").await;
    assert_eq!(hits.len(), 1, "reply word must find the post");
    assert_eq!(post_place(&hits[0]).0, post.id);
    assert_eq!(hits[0].content, "remember the pineapple");

    // A non-member gets nothing, whatever the word.
    for q in ["zebra", "oat", "pineapple"] {
        assert!(search(&server, &outsider.token, q).await.is_empty());
    }

    // Once the guest cannot view the forum, its posts vanish from search.
    deny_on_channel(&db_path, srv.id, forum.id, Permissions::VIEW_CHANNEL).await;
    for q in ["zebra", "oat", "pineapple"] {
        assert!(
            search(&server, &guest.token, q).await.is_empty(),
            "a user who cannot view the forum must get no hit for {q:?}"
        );
    }

    server.stop().await;
}
