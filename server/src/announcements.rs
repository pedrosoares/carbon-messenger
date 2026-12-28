//! Announcement channels (ticket #33).
//!
//! An announcement channel is an ordinary channel of kind `announcement`:
//! everyone with access reads it, but only roles holding the Post
//! Announcements permission post into it (enforced in [`crate::routes`]'s
//! send-message handler, which checks [`Action::PostAnnouncement`] there).
//!
//! On top of that, a manager of another server may *follow* an announcement
//! channel: new announcements are copied into a channel of their choosing,
//! marked with the source they came from. This module owns the follow
//! endpoints and the copy logic that runs when an announcement is posted.
//!
//! The copy is a plain message row in the target channel with the source
//! stored denormalized on it (no foreign keys), so it still shows where it
//! came from even if the source channel or server is later deleted.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, post},
    Json, Router,
};
use carbonis_protocol::{
    ChannelFollow, FollowChannelRequest, ForwardedSource, Message, ServerEvent,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes,
    state::AppState,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/follow",
            post(follow_channel),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/follows",
            get(list_follows),
        )
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/follow/{target_server_id}/{target_channel_id}",
            delete(unfollow_channel),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// the copy logic
// ---------------------------------------------------------------------------

/// Copy a freshly posted announcement into every channel that follows it.
///
/// Called right after a message is posted into an announcement channel. For
/// each follow of the source channel, a copy is inserted into the target
/// channel, marked with the source it came from, and fanned out live to the
/// target server's members so it appears as quickly as an ordinary message
/// (NFR-1).
///
/// The source server and channel names are read once and stored denormalized
/// on every copy, so a copy survives the source being deleted.
pub(crate) async fn copy_to_follows(
    state: &AppState,
    source_channel_id: Uuid,
    message: &Message,
) -> Result<()> {
    // The source server and channel names, stored on each copy.
    let Some(source) = sqlx::query(
        "SELECT c.server_id, s.name AS server_name, c.name AS channel_name
         FROM channels c JOIN servers s ON s.id = c.server_id
         WHERE c.id = ?",
    )
    .bind(source_channel_id.to_string())
    .fetch_optional(&state.db)
    .await?
    else {
        // The source channel is gone; nothing to copy into.
        return Ok(());
    };
    let source_server_id = routes::uuid_of(&source, "server_id")?;
    let source_server_name: String = source.try_get("server_name").map_err(AppError::Internal)?;
    let source_channel_name: String = source.try_get("channel_name").map_err(AppError::Internal)?;

    let rows = sqlx::query(
        "SELECT target_server_id, target_channel_id
         FROM announcement_follows WHERE source_channel_id = ?",
    )
    .bind(source_channel_id.to_string())
    .fetch_all(&state.db)
    .await?;

    for row in rows {
        let target_server_id = routes::uuid_of(&row, "target_server_id")?;
        let target_channel_id = routes::uuid_of(&row, "target_channel_id")?;

        let result = sqlx::query(
            "INSERT INTO messages (channel_id, author_id, content, reply_to, created_at,
                                   forwarded_server_id, forwarded_server_name,
                                   forwarded_channel_id, forwarded_channel_name)
             VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?)",
        )
        .bind(target_channel_id.to_string())
        .bind(message.author_id.to_string())
        .bind(&message.content)
        .bind(message.created_at)
        .bind(source_server_id.to_string())
        .bind(&source_server_name)
        .bind(source_channel_id.to_string())
        .bind(&source_channel_name)
        .execute(&state.db)
        .await?;
        let copy_id = result.last_insert_rowid();

        let copy = Message {
            id: copy_id,
            channel_id: target_channel_id,
            author_id: message.author_id,
            author_name: message.author_name.clone(),
            content: message.content.clone(),
            created_at: message.created_at,
            // A reply quotes a message in the source channel, which does not
            // exist in the target channel, so the copy is not a reply.
            reply_to: None,
            reactions: Vec::new(),
            via_webhook: false,
            // The copy is a text snapshot in another channel; the source
            // message's files stay in their own channel and are not duplicated.
            attachments: Vec::new(),
            forwarded_from: Some(ForwardedSource {
                server_id: source_server_id,
                server_name: source_server_name.clone(),
                channel_id: source_channel_id,
                channel_name: source_channel_name.clone(),
            }),
        };

        // Live fan-out to the target server's members, exactly like an
        // ordinary message: the hub only delivers to members' sockets.
        let members = permissions::member_ids(state, target_server_id).await;
        state
            .hub
            .send_to_server(
                target_server_id,
                &members,
                ServerEvent::MessageCreated {
                    server_id: target_server_id,
                    channel_id: target_channel_id,
                    message: copy,
                },
            )
            .await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// follow endpoints
// ---------------------------------------------------------------------------

/// Follow an announcement channel: new announcements are copied into a
/// channel of another server the caller manages.
///
/// The caller must be able to read the source announcement channel ("with
/// access") and manage the target server ("a manager of another server").
async fn follow_channel(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<FollowChannelRequest>,
) -> Result<(StatusCode, Json<ChannelFollow>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;

    // The source channel must exist, belong to this server, and be an
    // announcement channel.
    let source = sqlx::query("SELECT server_id, kind FROM channels WHERE id = ?")
        .bind(channel_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let source_server_id = routes::uuid_of(&source, "server_id")?;
    if source_server_id != server_id {
        return Err(AppError::NotFound);
    }
    let kind: String = source.try_get("kind").map_err(AppError::Internal)?;
    if kind != "announcement" {
        return Err(AppError::BadRequest(
            "only announcement channels can be followed".into(),
        ));
    }

    // The caller must be able to read the source announcement channel.
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;

    let target_server_id = body.server_id;
    let target_channel_id = body.channel_id;
    if target_server_id == server_id {
        return Err(AppError::BadRequest(
            "a channel cannot follow itself".into(),
        ));
    }

    // The caller must manage the target server.
    permissions::check(
        &state,
        user.id,
        Action::ManageServer,
        target_server_id,
        None,
    )
    .await?;

    // The target channel must exist in the target server.
    let target = sqlx::query("SELECT name, kind FROM channels WHERE id = ? AND server_id = ?")
        .bind(target_channel_id.to_string())
        .bind(target_server_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let target_channel_name: String = target.try_get("name").map_err(AppError::Internal)?;
    let target_kind: String = target.try_get("kind").map_err(AppError::Internal)?;
    if target_kind == "forum" {
        return Err(AppError::BadRequest(
            "announcements cannot be copied into a forum channel".into(),
        ));
    }
    let target_server_name: String = sqlx::query_scalar("SELECT name FROM servers WHERE id = ?")
        .bind(target_server_id.to_string())
        .fetch_one(&state.db)
        .await
        .map_err(|_| AppError::NotFound)?;

    let now = now_ms();
    // One follow per (source, target) pair: a second manager following the
    // same channel into the same target does not create a second copy.
    sqlx::query(
        "INSERT OR IGNORE INTO announcement_follows
            (source_channel_id, target_server_id, target_channel_id, followed_by, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(target_server_id.to_string())
    .bind(target_channel_id.to_string())
    .bind(user.id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(ChannelFollow {
            source_channel_id: channel_id,
            target_server_id,
            target_server_name,
            target_channel_id,
            target_channel_name,
            followed_by: user.id,
            created_at: now,
        }),
    ))
}

/// Stop following an announcement channel: its announcements are no longer
/// copied into the target channel.
async fn unfollow_channel(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id, target_server_id, target_channel_id)): Path<(
        String,
        String,
        String,
        String,
    )>,
) -> Result<StatusCode> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    let target_server_id = routes::parse_uuid(&target_server_id)?;
    let target_channel_id = routes::parse_uuid(&target_channel_id)?;

    // The caller must be able to read the source announcement channel.
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;

    let result = sqlx::query(
        "DELETE FROM announcement_follows
         WHERE source_channel_id = ? AND target_server_id = ? AND target_channel_id = ?",
    )
    .bind(channel_id.to_string())
    .bind(target_server_id.to_string())
    .bind(target_channel_id.to_string())
    .execute(&state.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The channels that follow an announcement channel, oldest first.
async fn list_follows(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<ChannelFollow>>> {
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

    let rows = sqlx::query(
        "SELECT f.source_channel_id, f.target_server_id, s.name AS target_server_name,
                f.target_channel_id, c.name AS target_channel_name, f.followed_by, f.created_at
         FROM announcement_follows f
         JOIN servers s ON s.id = f.target_server_id
         JOIN channels c ON c.id = f.target_channel_id
         WHERE f.source_channel_id = ?
         ORDER BY f.created_at, f.rowid",
    )
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(ChannelFollow {
            source_channel_id: routes::uuid_of(&row, "source_channel_id")?,
            target_server_id: routes::uuid_of(&row, "target_server_id")?,
            target_server_name: row
                .try_get("target_server_name")
                .map_err(AppError::Internal)?,
            target_channel_id: routes::uuid_of(&row, "target_channel_id")?,
            target_channel_name: row
                .try_get("target_channel_name")
                .map_err(AppError::Internal)?,
            followed_by: routes::uuid_of(&row, "followed_by")?,
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        });
    }
    Ok(Json(out))
}
