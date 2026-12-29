//! Stage channels (ticket #11).
//!
//! A stage channel is a larger-talk format: only invited speakers publish
//! audio, the audience listens. The server is the source of truth for who may
//! speak:
//!
//! - the voice-token route grants `can_publish` only to members listed in
//!   [`stage_speakers`], so the media server — not just the UI — stops
//!   audience members from publishing audio (NFR-2, NFR-4);
//! - moving a speaker back to the audience removes their row and broadcasts
//!   the new state, so every client mutes them;
//! - only members holding the Manage Stage permission (or the owner) may
//!   invite, remove, start or end.

use carbonis_protocol::{ServerEvent, StageState};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::now_ms,
    error::{AppError, Result},
    permissions,
    state::AppState,
};

/// Make sure the channel exists in the server and is a stage channel, and
/// return its id. Any other kind is a bad request.
pub async fn require_stage_channel(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
) -> Result<()> {
    let row = sqlx::query("SELECT kind FROM channels WHERE id = ? AND server_id = ?")
        .bind(channel_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let kind: String = row.try_get("kind").map_err(AppError::Internal)?;
    if kind != "stage" {
        return Err(AppError::BadRequest(
            "channel is not a stage channel".into(),
        ));
    }
    // The stage row is created on first use so a fresh channel starts with an
    // empty stage.
    sqlx::query("INSERT OR IGNORE INTO stage_channels (channel_id) VALUES (?)")
        .bind(channel_id.to_string())
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Whether `user_id` is currently a speaker in the stage channel. The
/// voice-token route uses this to decide `can_publish`.
pub async fn is_speaker(state: &AppState, channel_id: Uuid, user_id: Uuid) -> Result<bool> {
    let row =
        sqlx::query("SELECT 1 AS one FROM stage_speakers WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id.to_string())
            .bind(user_id.to_string())
            .fetch_optional(&state.db)
            .await?;
    Ok(row.is_some())
}

/// Load the live state of a stage channel: speakers, raised hands and topic.
pub async fn load_state(state: &AppState, channel_id: Uuid) -> Result<StageState> {
    let row = sqlx::query("SELECT topic, started FROM stage_channels WHERE channel_id = ?")
        .bind(channel_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    let (topic, started) = match row {
        Some(row) => (
            row.try_get::<Option<String>, _>("topic")
                .map_err(AppError::Internal)?,
            row.try_get::<i64, _>("started")
                .map_err(AppError::Internal)?
                != 0,
        ),
        None => (None, false),
    };

    let speaker_rows = sqlx::query(
        "SELECT user_id FROM stage_speakers WHERE channel_id = ? ORDER BY invited_at, user_id",
    )
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let speakers = speaker_rows
        .iter()
        .map(|row| {
            row.try_get::<String, _>("user_id")
                .map_err(AppError::Internal)
                .and_then(|s| {
                    Uuid::parse_str(&s)
                        .map_err(|e| AppError::Internal(sqlx::Error::Protocol(e.to_string())))
                })
        })
        .collect::<Result<Vec<Uuid>>>()?;

    let hand_rows = sqlx::query(
        "SELECT user_id FROM stage_hands WHERE channel_id = ? ORDER BY raised_at, user_id",
    )
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let raised_hands = hand_rows
        .iter()
        .map(|row| {
            row.try_get::<String, _>("user_id")
                .map_err(AppError::Internal)
                .and_then(|s| {
                    Uuid::parse_str(&s)
                        .map_err(|e| AppError::Internal(sqlx::Error::Protocol(e.to_string())))
                })
        })
        .collect::<Result<Vec<Uuid>>>()?;

    Ok(StageState {
        channel_id,
        speakers,
        raised_hands,
        topic,
        started,
    })
}

/// Broadcast the current stage state to every member who can view the
/// channel. Called after every change so all clients stay in sync.
pub async fn broadcast(state: &AppState, server_id: Uuid, channel_id: Uuid) {
    if let Ok(stage) = load_state(state, channel_id).await {
        permissions::send_to_channel(
            state,
            server_id,
            channel_id,
            ServerEvent::StageState {
                server_id,
                channel_id,
                state: stage,
            },
        )
        .await;
    }
}

/// Raise or lower the caller's hand. Audience members only: a speaker's hand
/// is lowered automatically when they are invited.
pub async fn set_hand(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    user_id: Uuid,
    raised: bool,
) -> Result<()> {
    permissions::check(
        state,
        user_id,
        permissions::Action::Connect,
        server_id,
        Some(channel_id),
    )
    .await?;
    permissions::require_not_timed_out(state, user_id, server_id).await?;
    require_stage_channel(state, server_id, channel_id).await?;

    if raised {
        sqlx::query(
            "INSERT OR IGNORE INTO stage_hands (channel_id, user_id, raised_at) VALUES (?, ?, ?)",
        )
        .bind(channel_id.to_string())
        .bind(user_id.to_string())
        .bind(now_ms())
        .execute(&state.db)
        .await?;
    } else {
        sqlx::query("DELETE FROM stage_hands WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id.to_string())
            .bind(user_id.to_string())
            .execute(&state.db)
            .await?;
    }
    broadcast(state, server_id, channel_id).await;
    Ok(())
}

/// Invite a member on stage or move them back to the audience. Requires the
/// Manage Stage permission (NFR-2: the server refuses everyone else).
pub async fn set_speaker(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    actor_id: Uuid,
    user_id: Uuid,
    speak: bool,
) -> Result<()> {
    permissions::check(
        state,
        actor_id,
        permissions::Action::ManageStage,
        server_id,
        None,
    )
    .await?;
    permissions::check(
        state,
        actor_id,
        permissions::Action::Connect,
        server_id,
        Some(channel_id),
    )
    .await?;
    require_stage_channel(state, server_id, channel_id).await?;

    // The target must be a member of the server.
    let member =
        sqlx::query("SELECT 1 AS one FROM server_members WHERE server_id = ? AND user_id = ?")
            .bind(server_id.to_string())
            .bind(user_id.to_string())
            .fetch_optional(&state.db)
            .await?;
    if member.is_none() {
        return Err(AppError::NotFound);
    }

    if speak {
        sqlx::query("INSERT OR IGNORE INTO stage_speakers (channel_id, user_id, invited_at) VALUES (?, ?, ?)")
            .bind(channel_id.to_string())
            .bind(user_id.to_string())
            .bind(now_ms())
            .execute(&state.db)
            .await?;
        // Being on stage lowers the hand.
        sqlx::query("DELETE FROM stage_hands WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id.to_string())
            .bind(user_id.to_string())
            .execute(&state.db)
            .await?;
    } else {
        sqlx::query("DELETE FROM stage_speakers WHERE channel_id = ? AND user_id = ?")
            .bind(channel_id.to_string())
            .bind(user_id.to_string())
            .execute(&state.db)
            .await?;
    }
    broadcast(state, server_id, channel_id).await;
    Ok(())
}

/// Start the stage with a topic. Requires the Manage Stage permission.
pub async fn start(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    actor_id: Uuid,
    topic: &str,
) -> Result<()> {
    permissions::check(
        state,
        actor_id,
        permissions::Action::ManageStage,
        server_id,
        None,
    )
    .await?;
    require_stage_channel(state, server_id, channel_id).await?;
    let topic = topic.trim();
    if topic.is_empty() || topic.chars().count() > 200 {
        return Err(AppError::BadRequest("invalid topic".into()));
    }
    sqlx::query("UPDATE stage_channels SET topic = ?, started = 1, started_by = ?, started_at = ? WHERE channel_id = ?")
        .bind(topic)
        .bind(actor_id.to_string())
        .bind(now_ms())
        .bind(channel_id.to_string())
        .execute(&state.db)
        .await?;
    broadcast(state, server_id, channel_id).await;
    Ok(())
}

/// End the stage: clears the topic and the started flag. Speakers keep their
/// rows so the talk can resume, but the stage is no longer live. Requires the
/// Manage Stage permission.
pub async fn end(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    actor_id: Uuid,
) -> Result<()> {
    permissions::check(
        state,
        actor_id,
        permissions::Action::ManageStage,
        server_id,
        None,
    )
    .await?;
    require_stage_channel(state, server_id, channel_id).await?;
    sqlx::query("UPDATE stage_channels SET topic = NULL, started = 0, started_by = NULL, started_at = NULL WHERE channel_id = ?")
        .bind(channel_id.to_string())
        .execute(&state.db)
        .await?;
    broadcast(state, server_id, channel_id).await;
    Ok(())
}
