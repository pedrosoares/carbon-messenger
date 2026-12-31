//! End-to-end tests for forum tags (ticket #60): a channel's managers add and
//! delete them, members put them on posts, and everyone sees them on the
//! post list and on an open post. Who may manage tags is enforced at the API.

use std::sync::Arc;

use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateForumPostRequest,
    CreateForumTagRequest, CreateRoleRequest, CreateServerRequest, ForumPost, ForumPostsResponse,
    ForumTag, ForumTagsResponse, Invite, Permissions, RegisterRequest, Role, Server,
    SetMemberRolesRequest,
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
    assert!(resp.status().is_success(), "register failed");
    resp.json().await.expect("register body")
}

async fn create_server(server: &TestServer, token: &str) -> Server {
    let resp = reqwest::Client::new()
        .post(server.url("/api/servers"))
        .bearer_auth(token)
        .json(&CreateServerRequest {
            name: "Games".into(),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn create_channel(
    server: &TestServer,
    token: &str,
    server_id: Uuid,
    name: &str,
    kind: ChannelKind,
) -> Channel {
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/channels")))
        .bearer_auth(token)
        .json(&CreateChannelRequest {
            name: name.into(),
            kind: Some(kind),
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn join(server: &TestServer, owner: &str, guest: &str, server_id: Uuid) {
    let invite: Invite = reqwest::Client::new()
        .post(server.url(&format!("/api/servers/{server_id}/invites")))
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .post(server.url(&format!("/api/invites/{}/join", invite.code)))
        .bearer_auth(guest)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
}

/// A database path in its own directory. Dropping the `TempDir` removes the
/// database together with its `-wal` and `-shm` files.
fn temp_db(name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::Builder::new()
        .prefix(&format!("carbonis-forum-tags-{name}-"))
        .tempdir()
        .unwrap();
    let path = dir.path().join("carbonis.db").to_str().unwrap().to_string();
    (dir, path)
}

struct Forum {
    _tmp: tempfile::TempDir,
    server: TestServer,
    owner: AuthResponse,
    guest: AuthResponse,
    server_id: Uuid,
    channel: Channel,
    base: String,
}

async fn setup(name: &str) -> Forum {
    let (tmp, db_path) = temp_db(name);
    let server = TestServer::start(&db_path).await;
    let owner = register(&server, "owner@example.com").await;
    let guest = register(&server, "guest@example.com").await;
    let server_id = create_server(&server, &owner.token).await.id;
    join(&server, &owner.token, &guest.token, server_id).await;
    let channel =
        create_channel(&server, &owner.token, server_id, "bugs", ChannelKind::Forum).await;
    let base = format!("/api/servers/{server_id}/channels/{}", channel.id);
    Forum {
        _tmp: tmp,
        server,
        owner,
        guest,
        server_id,
        channel,
        base,
    }
}

async fn add_tag(f: &Forum, token: &str, name: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(f.server.url(&format!("{}/tags", f.base)))
        .bearer_auth(token)
        .json(&CreateForumTagRequest { name: name.into() })
        .send()
        .await
        .unwrap()
}

async fn delete_tag(f: &Forum, token: &str, tag_id: Uuid) -> reqwest::Response {
    reqwest::Client::new()
        .delete(f.server.url(&format!("{}/tags/{tag_id}", f.base)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

async fn create_post(f: &Forum, token: &str, title: &str, tag_ids: Vec<Uuid>) -> reqwest::Response {
    reqwest::Client::new()
        .post(f.server.url(&format!("{}/posts", f.base)))
        .bearer_auth(token)
        .json(&CreateForumPostRequest {
            title: title.into(),
            content: "details".into(),
            tag_ids,
        })
        .send()
        .await
        .unwrap()
}

async fn list_posts(f: &Forum, token: &str) -> Vec<ForumPost> {
    let resp = reqwest::Client::new()
        .get(f.server.url(&format!("{}/posts", f.base)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json::<ForumPostsResponse>().await.unwrap().posts
}

async fn read_post(f: &Forum, token: &str, post_id: Uuid) -> ForumPost {
    let resp = reqwest::Client::new()
        .get(f.server.url(&format!("{}/posts/{post_id}", f.base)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json().await.unwrap()
}

async fn list_tags(f: &Forum, token: &str) -> Vec<ForumTag> {
    let resp = reqwest::Client::new()
        .get(f.server.url(&format!("{}/tags", f.base)))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    resp.json::<ForumTagsResponse>().await.unwrap().tags
}

/// Give `member` a new role holding `permissions`, through the role API.
async fn grant_role(f: &Forum, member: &AuthResponse, permissions: Permissions) {
    let role: Role = reqwest::Client::new()
        .post(f.server.url(&format!("/api/servers/{}/roles", f.server_id)))
        .bearer_auth(&f.owner.token)
        .json(&CreateRoleRequest {
            name: "Triage".into(),
            permissions: Some(permissions),
            position: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = reqwest::Client::new()
        .put(f.server.url(&format!(
            "/api/servers/{}/members/{}/roles",
            f.server_id, member.user.id
        )))
        .bearer_auth(&f.owner.token)
        .json(&SetMemberRolesRequest {
            role_ids: vec![role.id],
        })
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "set roles: {}", resp.status());
}

#[tokio::test]
async fn owner_adds_and_deletes_tags_and_they_are_listed_by_name() {
    let f = setup("owner").await;

    let resp = add_tag(&f, &f.owner.token, "  Bug  ").await;
    assert_eq!(resp.status(), 201);
    let bug: ForumTag = resp.json().await.unwrap();
    assert_eq!(bug.name, "Bug", "the name is trimmed");
    assert_eq!(bug.channel_id, f.channel.id);

    assert_eq!(add_tag(&f, &f.owner.token, "Feedback").await.status(), 201);
    // The name is taken in this channel.
    assert_eq!(add_tag(&f, &f.owner.token, "Bug").await.status(), 409);
    // Empty and too long names are refused.
    assert_eq!(add_tag(&f, &f.owner.token, "   ").await.status(), 400);
    assert_eq!(
        add_tag(&f, &f.owner.token, &"x".repeat(31)).await.status(),
        400
    );

    let names: Vec<String> = list_tags(&f, &f.guest.token)
        .await
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, vec!["Bug", "Feedback"]);

    assert_eq!(delete_tag(&f, &f.owner.token, bug.id).await.status(), 204);
    assert_eq!(delete_tag(&f, &f.owner.token, bug.id).await.status(), 404);
    let names: Vec<String> = list_tags(&f, &f.owner.token)
        .await
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, vec!["Feedback"]);
}

#[tokio::test]
async fn member_without_manage_channels_is_refused_at_the_api() {
    let f = setup("denied").await;
    let tag: ForumTag = add_tag(&f, &f.owner.token, "Bug")
        .await
        .json()
        .await
        .unwrap();

    // Direct API calls by a plain member are refused, for add and delete.
    assert_eq!(add_tag(&f, &f.guest.token, "Sneaky").await.status(), 403);
    assert_eq!(delete_tag(&f, &f.guest.token, tag.id).await.status(), 403);
    // Still there, and the refused add left nothing behind.
    let names: Vec<String> = list_tags(&f, &f.guest.token)
        .await
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, vec!["Bug"]);

    // Permission to post is not permission to manage tags.
    let resp = create_post(&f, &f.guest.token, "Crash", vec![tag.id]).await;
    assert_eq!(resp.status(), 201);
}

#[tokio::test]
async fn role_with_manage_channels_manages_tags() {
    let f = setup("role").await;
    assert_eq!(add_tag(&f, &f.guest.token, "Early").await.status(), 403);

    grant_role(&f, &f.guest, Permissions::MANAGE_CHANNELS).await;

    let tag: ForumTag = add_tag(&f, &f.guest.token, "Feedback")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(delete_tag(&f, &f.guest.token, tag.id).await.status(), 204);
}

#[tokio::test]
async fn member_picks_tags_shown_on_the_list_and_the_open_post() {
    let f = setup("pick").await;
    let bug: ForumTag = add_tag(&f, &f.owner.token, "Bug")
        .await
        .json()
        .await
        .unwrap();
    let feedback: ForumTag = add_tag(&f, &f.owner.token, "Feedback")
        .await
        .json()
        .await
        .unwrap();

    let resp = create_post(&f, &f.guest.token, "Crash on start", vec![bug.id]).await;
    assert_eq!(resp.status(), 201);
    let post: ForumPost = resp.json().await.unwrap();
    assert_eq!(post.tags, vec![bug.clone()]);

    let posts = list_posts(&f, &f.owner.token).await;
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].tags, vec![bug.clone()]);

    let opened = read_post(&f, &f.owner.token, post.id).await;
    assert_eq!(opened.tags, vec![bug.clone()]);

    // A post without tags has none.
    let plain: ForumPost = create_post(&f, &f.owner.token, "Question", vec![])
        .await
        .json()
        .await
        .unwrap();
    assert!(plain.tags.is_empty());

    // Several tags at once, and a repeated id counts once.
    let both: ForumPost = create_post(
        &f,
        &f.owner.token,
        "Both",
        vec![feedback.id, bug.id, feedback.id],
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(both.tags.len(), 2);
}

#[tokio::test]
async fn tag_of_another_channel_cannot_be_put_on_a_post() {
    let f = setup("foreign").await;
    let other = create_channel(
        &f.server,
        &f.owner.token,
        f.server_id,
        "ideas",
        ChannelKind::Forum,
    )
    .await;
    let foreign: ForumTag = reqwest::Client::new()
        .post(f.server.url(&format!(
            "/api/servers/{}/channels/{}/tags",
            f.server_id, other.id
        )))
        .bearer_auth(&f.owner.token)
        .json(&CreateForumTagRequest {
            name: "Idea".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let resp = create_post(&f, &f.guest.token, "Wrong", vec![foreign.id]).await;
    assert_eq!(resp.status(), 400);
    assert!(list_posts(&f, &f.owner.token).await.is_empty());
}

#[tokio::test]
async fn deleting_a_tag_removes_it_from_posts_and_keeps_the_posts() {
    let f = setup("delete").await;
    let bug: ForumTag = add_tag(&f, &f.owner.token, "Bug")
        .await
        .json()
        .await
        .unwrap();
    let post: ForumPost = create_post(&f, &f.guest.token, "Crash", vec![bug.id])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(post.tags.len(), 1);

    assert_eq!(delete_tag(&f, &f.owner.token, bug.id).await.status(), 204);

    let posts = list_posts(&f, &f.guest.token).await;
    assert_eq!(posts.len(), 1, "the post stays");
    assert_eq!(posts[0].id, post.id);
    assert!(posts[0].tags.is_empty());
    assert!(read_post(&f, &f.guest.token, post.id).await.tags.is_empty());

    // A deleted tag cannot be put on a new post.
    let resp = create_post(&f, &f.guest.token, "After", vec![bug.id]).await;
    assert_eq!(resp.status(), 400);
    f.server.stop().await;
}
