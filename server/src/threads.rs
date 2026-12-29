//! Threads (ticket #20): conversations started from a message.
//!
//! A thread belongs to the channel of its parent message. Access follows the
//! channel: whoever cannot view the parent channel cannot read or post in the
//! thread, checked server-side on every request. Thread messages carry
//! `thread_id` and never appear in the channel's own timeline.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use carbonis_protocol::{
    CreateThreadRequest, Message, MessagesResponse, ServerEvent, Thread, ThreadsResponse,
};
use sqlx::{sqlite::SqliteRow, Row};
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes,
    state::AppState,
};

const MAX_TITLE_LEN: usize = 100;

/// Each thread with its creator and its activity counters.
const THREAD_SELECT: &str = "SELECT t.id, t.channel_id, t.parent_message_id, t.title,
               t.created_by, t.created_at, u.username AS created_by_name,
               (SELECT COUNT(*) FROM messages m WHERE m.thread_id = t.id) AS reply_count,
               COALESCE((SELECT MAX(m2.created_at) FROM messages m2 WHERE m2.thread_id = t.id),
                        t.created_at) AS last_message_at
        FROM threads t
        JOIN users u ON u.id = t.created_by";

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/threads",
            get(list_threads).post(create_thread),
        )
        .route(
            "/api/threads/{thread_id}/messages",
            get(list_thread_messages).post(send_thread_message),
        )
        .with_state(state)
}

fn row_to_thread(row: &SqliteRow) -> Result<Thread> {
    Ok(Thread {
        id: routes::uuid_of(row, "id")?,
        channel_id: routes::uuid_of(row, "channel_id")?,
        parent_message_id: row
            .try_get("parent_message_id")
            .map_err(AppError::Internal)?,
        title: row.try_get("title").map_err(AppError::Internal)?,
        created_by: routes::uuid_of(row, "created_by")?,
        created_by_name: row.try_get("created_by_name").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        reply_count: row.try_get("reply_count").map_err(AppError::Internal)?,
        last_message_at: row.try_get("last_message_at").map_err(AppError::Internal)?,
    })
}

/// The channel a thread lives in, with its server. Threads inherit the
/// channel's access rules, so every thread endpoint resolves this first.
async fn thread_channel(state: &AppState, thread_id: Uuid) -> Result<(Uuid, Uuid)> {
    let row = sqlx::query("SELECT id AS channel_id, server_id FROM channels WHERE id = (SELECT channel_id FROM threads WHERE id = ?)")
        .bind(thread_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok((
        routes::uuid_of(&row, "channel_id")?,
        routes::uuid_of(&row, "server_id")?,
    ))
}

async fn create_thread(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<CreateThreadRequest>,
) -> Result<(StatusCode, Json<Thread>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    // Posting in a thread follows the channel's posting rules.
    let channel_kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM channels WHERE id = ? AND server_id = ?")
            .bind(channel_id.to_string())
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?;
    let action = match channel_kind.as_deref() {
        Some("announcement") => Action::PostAnnouncement,
        _ => Action::PostMessage,
    };
    permissions::check(&state, user.id, action, server_id, Some(channel_id)).await?;
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    let title = body.title.trim();
    if title.is_empty() || title.len() > MAX_TITLE_LEN {
        return Err(AppError::BadRequest(format!(
            "title must be 1-{MAX_TITLE_LEN} characters"
        )));
    }

    // The parent must be a message of this channel that is not itself a
    // thread message or a forum post's text.
    let parent_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ? AND channel_id = ?
                        AND thread_id IS NULL AND post_id IS NULL)",
    )
    .bind(body.parent_message_id)
    .bind(channel_id.to_string())
    .fetch_one(&state.db)
    .await?;
    if !parent_exists {
        return Err(AppError::BadRequest(
            "the message to thread from is not in this channel".into(),
        ));
    }

    let id = Uuid::new_v4();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO threads (id, channel_id, parent_message_id, title, created_by, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(channel_id.to_string())
    .bind(body.parent_message_id)
    .bind(title)
    .bind(user.id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    let row = sqlx::query(&format!("{THREAD_SELECT} WHERE t.id = ?"))
        .bind(id.to_string())
        .fetch_one(&state.db)
        .await?;
    let thread = row_to_thread(&row)?;

    // Live delivery to the members who may view the channel; thread access
    // is channel access, so this is exactly the right audience.
    permissions::send_to_channel(
        &state,
        server_id,
        channel_id,
        ServerEvent::ThreadCreated {
            server_id,
            channel_id,
            thread: thread.clone(),
        },
    )
    .await;

    Ok((StatusCode::CREATED, Json(thread)))
}

async fn list_threads(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
) -> Result<Json<ThreadsResponse>> {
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

    let rows = sqlx::query(&format!(
        "{THREAD_SELECT} WHERE t.channel_id = ?
         ORDER BY last_message_at DESC, t.id DESC"
    ))
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let threads = rows.iter().map(row_to_thread).collect::<Result<_>>()?;
    Ok(Json(ThreadsResponse { threads }))
}

#[derive(serde::Deserialize)]
pub struct ThreadMessagesQuery {
    /// Return only messages older than this id (pagination).
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

async fn list_thread_messages(
    State(state): State<AppState>,
    user: AuthUser,
    Path(thread_id): Path<String>,
    Query(query): Query<ThreadMessagesQuery>,
) -> Result<Json<MessagesResponse>> {
    let thread_id = routes::parse_uuid(&thread_id)?;
    let (channel_id, server_id) = thread_channel(&state, thread_id).await?;
    // A thread is only as readable as its channel (NFR-2).
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;

    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let rows = if let Some(before) = query.before {
        sqlx::query(&format!(
            "{} WHERE m.thread_id = ? AND m.id < ? ORDER BY m.id DESC LIMIT ?",
            routes::MESSAGE_SELECT
        ))
        .bind(thread_id.to_string())
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query(&format!(
            "{} WHERE m.thread_id = ? ORDER BY m.id DESC LIMIT ?",
            routes::MESSAGE_SELECT
        ))
        .bind(thread_id.to_string())
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    };

    let has_more = rows.len() as i64 > limit;
    let mut messages: Vec<Message> = rows
        .iter()
        .take(limit as usize)
        .map(routes::row_to_message)
        .collect::<Result<_>>()?;
    messages.reverse(); // oldest first
    routes::attach_reactions(&state, &mut messages).await?;
    routes::attach_attachments(&state, &mut messages).await?;
    Ok(Json(MessagesResponse { messages, has_more }))
}

async fn send_thread_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path(thread_id): Path<String>,
    Json(body): Json<carbonis_protocol::SendMessageRequest>,
) -> Result<(StatusCode, Json<Message>)> {
    let thread_id = routes::parse_uuid(&thread_id)?;
    let (channel_id, server_id) = thread_channel(&state, thread_id).await?;
    // Posting in a thread follows the channel's posting rules.
    let channel_kind: Option<String> = sqlx::query_scalar("SELECT kind FROM channels WHERE id = ?")
        .bind(channel_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    let action = match channel_kind.as_deref() {
        Some("announcement") => Action::PostAnnouncement,
        _ => Action::PostMessage,
    };
    permissions::check(&state, user.id, action, server_id, Some(channel_id)).await?;
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    let content = body.content.trim();
    if content.is_empty() || content.len() > routes::MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            routes::MAX_MESSAGE_LEN
        )));
    }
    crate::automod::check_message(&state, server_id, user.id, content).await?;

    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at, thread_id)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(content)
    .bind(now)
    .bind(thread_id.to_string())
    .execute(&state.db)
    .await?;
    // The id comes from the INSERT's own result: the pool may hand a
    // different connection to a follow-up `SELECT last_insert_rowid()`.
    let message_id = result.last_insert_rowid();

    let row = sqlx::query(&format!("{} WHERE m.id = ?", routes::MESSAGE_SELECT))
        .bind(message_id)
        .fetch_one(&state.db)
        .await?;
    let mut message = routes::row_to_message(&row)?;
    let messages = std::slice::from_mut(&mut message);
    routes::attach_reactions(&state, messages).await?;
    routes::attach_attachments(&state, messages).await?;

    // Live delivery to the members who may view the channel.
    permissions::send_to_channel(
        &state,
        server_id,
        channel_id,
        ServerEvent::ThreadMessageCreated {
            server_id,
            channel_id,
            thread_id,
            message: message.clone(),
        },
    )
    .await;

    Ok((StatusCode::CREATED, Json(message)))
}
