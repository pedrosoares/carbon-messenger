//! Forum channels (ticket #12): titled posts instead of chat.
//!
//! A post is a `forum_posts` row plus its text, stored as the first message
//! carrying that `post_id`. Creating one goes through the same checks as
//! sending a message; listing and reading need View Channel.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use carbonis_protocol::{
    CreateForumPostRequest, CreateForumTagRequest, ForumPost, ForumPostsResponse, ForumTag,
    ForumTagsResponse, ListPostsQuery, Message, MessagesResponse, PostSort, ServerEvent,
};
use sqlx::{sqlite::SqliteRow, Row};
use std::collections::HashMap;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes,
    state::AppState,
};

const MAX_TITLE_LEN: usize = 100;
const MAX_TAG_LEN: usize = 30;

/// Each post with its author, its opening message and its last activity: the
/// newest message in the post, which is the post itself until someone replies.
const POST_SELECT: &str = "SELECT p.id, p.channel_id, p.author_id, p.title, p.created_at,
               u.username AS author_name, m.id AS message_id, m.content,
               COALESCE((SELECT MAX(created_at) FROM messages WHERE post_id = p.id),
                        p.created_at) AS last_activity_at
        FROM forum_posts p
        JOIN users u ON u.id = p.author_id
        JOIN messages m ON m.id = (SELECT MIN(id) FROM messages WHERE post_id = p.id)";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/posts",
            get(list_posts).post(create_post),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/posts/{post_id}",
            get(read_post),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/tags",
            get(list_tags).post(create_tag),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/tags/{tag_id}",
            axum::routing::delete(delete_tag),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/posts/{post_id}/messages",
            get(list_replies).post(create_reply),
        )
        .with_state(state)
}

/// Refuse a channel that is not a forum. Call after the permission check, so
/// the answer tells nothing to someone without access.
async fn require_forum(state: &AppState, channel_id: Uuid) -> Result<()> {
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM channels WHERE id = ?")
        .bind(channel_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    if kind.as_deref() != Some("forum") {
        return Err(AppError::BadRequest("not a forum channel".into()));
    }
    Ok(())
}

fn row_to_post(row: &SqliteRow) -> Result<ForumPost> {
    Ok(ForumPost {
        id: routes::uuid_of(row, "id")?,
        channel_id: routes::uuid_of(row, "channel_id")?,
        author_id: routes::uuid_of(row, "author_id")?,
        author_name: row.try_get("author_name").map_err(AppError::Internal)?,
        title: row.try_get("title").map_err(AppError::Internal)?,
        content: row.try_get("content").map_err(AppError::Internal)?,
        message_id: row.try_get("message_id").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        last_activity_at: row
            .try_get("last_activity_at")
            .map_err(AppError::Internal)?,
        // Filled in by `attach_tags`.
        tags: Vec::new(),
    })
}

async fn create_post(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<CreateForumPostRequest>,
) -> Result<(StatusCode, Json<ForumPost>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::PostMessage,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    let title = body.title.trim();
    if title.is_empty() || title.len() > MAX_TITLE_LEN {
        return Err(AppError::BadRequest(format!(
            "title must be 1-{MAX_TITLE_LEN} characters"
        )));
    }
    let content = body.content.trim();
    if content.is_empty() || content.len() > routes::MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "post text must be 1-{} characters",
            routes::MAX_MESSAGE_LEN
        )));
    }
    // Title and text are filtered together, as the one post they are.
    crate::automod::check_message(&state, server_id, user.id, &format!("{title}\n{content}"))
        .await?;
    let tag_ids = checked_tag_ids(&state, channel_id, &body.tag_ids).await?;

    let id = Uuid::new_v4();
    let now = now_ms();
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO forum_posts (id, channel_id, author_id, title, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(title)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at, post_id)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(content)
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *tx)
    .await?;
    for tag_id in &tag_ids {
        sqlx::query("INSERT INTO forum_post_tags (post_id, tag_id) VALUES (?, ?)")
            .bind(id.to_string())
            .bind(tag_id.to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    let post = fetch_post(&state, channel_id, id).await?;

    // Live delivery, only to members who may view the channel.
    permissions::send_to_channel(
        &state,
        server_id,
        channel_id,
        ServerEvent::ForumPostCreated {
            server_id,
            post: post.clone(),
        },
    )
    .await;

    Ok((StatusCode::CREATED, Json(post)))
}

/// Put each post's tags on it (ticket #60), in one query for the channel.
async fn attach_tags(state: &AppState, channel_id: Uuid, posts: &mut [ForumPost]) -> Result<()> {
    let rows = sqlx::query(
        "SELECT pt.post_id, t.id, t.channel_id, t.name
         FROM forum_post_tags pt
         JOIN forum_tags t ON t.id = pt.tag_id
         WHERE t.channel_id = ?
         ORDER BY t.name, t.id",
    )
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut by_post: HashMap<Uuid, Vec<ForumTag>> = HashMap::new();
    for row in &rows {
        let post_id = routes::uuid_of(row, "post_id")?;
        by_post.entry(post_id).or_default().push(ForumTag {
            id: routes::uuid_of(row, "id")?,
            channel_id: routes::uuid_of(row, "channel_id")?,
            name: row.try_get("name").map_err(AppError::Internal)?,
        });
    }
    for post in posts.iter_mut() {
        post.tags = by_post.remove(&post.id).unwrap_or_default();
    }
    Ok(())
}

async fn fetch_post(state: &AppState, channel_id: Uuid, post_id: Uuid) -> Result<ForumPost> {
    let row = sqlx::query(&format!(
        "{POST_SELECT} WHERE p.id = ? AND p.channel_id = ?"
    ))
    .bind(post_id.to_string())
    .bind(channel_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let mut posts = vec![row_to_post(&row)?];
    attach_tags(state, channel_id, &mut posts).await?;
    Ok(posts.remove(0))
}

/// The tags a channel offers, by name.
async fn list_tags(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
) -> Result<Json<ForumTagsResponse>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;
    let rows = sqlx::query(
        "SELECT id, channel_id, name FROM forum_tags WHERE channel_id = ? ORDER BY name, id",
    )
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut tags = Vec::with_capacity(rows.len());
    for row in &rows {
        tags.push(tag_from_row(row)?);
    }
    Ok(Json(ForumTagsResponse { tags }))
}

fn tag_from_row(row: &SqliteRow) -> Result<ForumTag> {
    Ok(ForumTag {
        id: routes::uuid_of(row, "id")?,
        channel_id: routes::uuid_of(row, "channel_id")?,
        name: row.try_get("name").map_err(AppError::Internal)?,
    })
}

/// Add a tag to a forum channel. Needs Manage Channels, checked on the server:
/// a member without it is refused whatever the client shows.
async fn create_tag(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<CreateForumTagRequest>,
) -> Result<(StatusCode, Json<ForumTag>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(&state, user.id, Action::ManageChannels, server_id, None).await?;
    require_forum(&state, channel_id).await?;

    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_TAG_LEN {
        return Err(AppError::BadRequest(format!(
            "tag name must be 1-{MAX_TAG_LEN} characters"
        )));
    }
    let taken: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM forum_tags WHERE channel_id = ? AND name = ?")
            .bind(channel_id.to_string())
            .bind(name)
            .fetch_optional(&state.db)
            .await?;
    if taken.is_some() {
        return Err(AppError::Conflict(
            "this channel already has that tag".into(),
        ));
    }

    let tag = ForumTag {
        id: Uuid::new_v4(),
        channel_id,
        name: name.to_string(),
    };
    sqlx::query("INSERT INTO forum_tags (id, channel_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(tag.id.to_string())
        .bind(channel_id.to_string())
        .bind(&tag.name)
        .bind(now_ms())
        .execute(&state.db)
        .await?;
    Ok((StatusCode::CREATED, Json(tag)))
}

/// Delete a forum tag. It is removed from every post that carries it; the
/// posts themselves stay. Needs Manage Channels.
async fn delete_tag(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id, tag_id)): Path<(String, String, String)>,
) -> Result<StatusCode> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    let tag_id = routes::parse_uuid(&tag_id)?;
    permissions::check(&state, user.id, Action::ManageChannels, server_id, None).await?;
    require_forum(&state, channel_id).await?;

    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM forum_post_tags WHERE tag_id = ?")
        .bind(tag_id.to_string())
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query("DELETE FROM forum_tags WHERE id = ? AND channel_id = ?")
        .bind(tag_id.to_string())
        .bind(channel_id.to_string())
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The tag ids of a new post, checked against the channel's own tags.
async fn checked_tag_ids(
    state: &AppState,
    channel_id: Uuid,
    requested: &[Uuid],
) -> Result<Vec<Uuid>> {
    let owned: Vec<String> = sqlx::query_scalar("SELECT id FROM forum_tags WHERE channel_id = ?")
        .bind(channel_id.to_string())
        .fetch_all(&state.db)
        .await?;
    let mut ids: Vec<Uuid> = Vec::new();
    for id in requested {
        if !owned.contains(&id.to_string()) {
            return Err(AppError::BadRequest(
                "that tag does not belong to this forum channel".into(),
            ));
        }
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    Ok(ids)
}

async fn list_posts(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Query(query): Query<ListPostsQuery>,
) -> Result<Json<ForumPostsResponse>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;

    // The opening message id grows with every post, so it orders posts even
    // when two share a millisecond.
    let order = match query.sort {
        PostSort::LatestActivity => "last_activity_at DESC, m.id DESC",
        PostSort::Newest => "p.created_at DESC, m.id DESC",
    };
    let rows = sqlx::query(&format!(
        "{POST_SELECT} WHERE p.channel_id = ? ORDER BY {order}"
    ))
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut posts = rows.iter().map(row_to_post).collect::<Result<Vec<_>>>()?;
    attach_tags(&state, channel_id, &mut posts).await?;
    Ok(Json(ForumPostsResponse { posts }))
}

async fn read_post(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id, post_id)): Path<(String, String, String)>,
) -> Result<Json<ForumPost>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    let post_id = routes::parse_uuid(&post_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;
    Ok(Json(fetch_post(&state, channel_id, post_id).await?))
}

/// The replies of one post, oldest first (ticket #58). The post's own text is
/// the first message carrying its `post_id`, so it comes back here too and
/// the client can render the whole discussion in order.
async fn list_replies(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id, post_id)): Path<(String, String, String)>,
) -> Result<Json<MessagesResponse>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    let post_id = routes::parse_uuid(&post_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;
    // The post must exist and belong to this channel, so a reply can never be
    // read through another channel's post id.
    fetch_post(&state, channel_id, post_id).await?;

    let rows = sqlx::query(&format!(
        "{} WHERE m.post_id = ? ORDER BY m.id ASC",
        routes::MESSAGE_SELECT
    ))
    .bind(post_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut messages = Vec::with_capacity(rows.len());
    for row in &rows {
        messages.push(routes::row_to_message(row)?);
    }
    routes::attach_reactions(&state, &mut messages).await?;
    routes::attach_attachments(&state, &mut messages).await?;
    Ok(Json(MessagesResponse {
        messages,
        has_more: false,
    }))
}

/// Post a reply inside a forum post (ticket #58). The reply is a message
/// carrying the post's id, so it belongs to that post alone, and it goes
/// through the same checks as sending a message: Post Message, the timeout,
/// the server's verification level and AutoMod.
async fn create_reply(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id, post_id)): Path<(String, String, String)>,
    Json(request): Json<CreateForumPostRequest>,
) -> Result<StatusCode> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    let post_id = routes::parse_uuid(&post_id)?;
    permissions::check(
        &state,
        user.id,
        Action::PostMessage,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_forum(&state, channel_id).await?;
    // The post must exist and belong to this channel.
    fetch_post(&state, channel_id, post_id).await?;
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    let content = request.content.trim().to_string();
    if content.is_empty() || content.chars().count() > routes::MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            routes::MAX_MESSAGE_LEN
        )));
    }
    crate::automod::check_message(&state, server_id, user.id, &content).await?;

    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at, post_id)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(&content)
    .bind(now)
    .bind(post_id.to_string())
    .execute(&state.db)
    .await?;
    let message_id = result.last_insert_rowid();

    let message = Message {
        id: message_id,
        channel_id,
        author_id: user.id,
        author_name: user.username.clone(),
        content,
        created_at: now,
        reply_to: None,
        reactions: Vec::new(),
        via_webhook: false,
        forwarded_from: None,
        attachments: Vec::new(),
    };
    // Live for everyone reading the post; the channel fan-out already filters
    // by View Channel, so the reply reaches no one else.
    permissions::send_to_channel(
        &state,
        server_id,
        channel_id,
        ServerEvent::PostReplyCreated {
            server_id,
            channel_id,
            post_id,
            message,
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
