//! Server welcome screens (ticket #34).
//!
//! A manager of the server writes a short description and suggests a few
//! channels, each with a line of text. A member who joins while the screen is
//! enabled sees it until they dismiss it. Which channels a caller is shown is
//! decided here, so a channel they cannot view is never sent to them.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use carbonis_protocol::{
    ChannelKind, Permissions, UpdateWelcomeRequest, WelcomeChannel, WelcomeScreen,
    MAX_WELCOME_CHANNELS, MAX_WELCOME_DESCRIPTION, MAX_WELCOME_LINE,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::AuthUser,
    error::{AppError, Result},
    permissions::{self, Action, RoleContext},
    routes,
    state::AppState,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/welcome",
            get(get_welcome).put(update_welcome),
        )
        .route(
            "/api/servers/{server_id}/welcome/dismiss",
            post(dismiss_welcome),
        )
        .with_state(state)
}

/// Record that `user_id` has just joined, so the screen is shown to them if it
/// is enabled right now. Call only for a new membership.
pub(crate) async fn member_joined(state: &AppState, server_id: Uuid, user_id: Uuid) -> Result<()> {
    // Drop what is left from an earlier membership first.
    forget(state, server_id, user_id).await?;
    sqlx::query(
        "INSERT INTO welcome_pending (server_id, user_id)
         SELECT server_id, ? FROM welcome_screens WHERE server_id = ? AND enabled = 1",
    )
    .bind(user_id.to_string())
    .bind(server_id.to_string())
    .execute(&state.db)
    .await?;
    Ok(())
}

async fn forget(state: &AppState, server_id: Uuid, user_id: Uuid) -> Result<()> {
    sqlx::query("DELETE FROM welcome_pending WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(user_id.to_string())
        .execute(&state.db)
        .await?;
    Ok(())
}

async fn context(state: &AppState, user_id: Uuid, server_id: Uuid) -> Result<RoleContext> {
    permissions::check(state, user_id, Action::ViewServer, server_id, None).await?;
    permissions::role_context(state, user_id, server_id)
        .await?
        .ok_or(AppError::Forbidden)
}

/// The stored suggestions, whoever may see them.
async fn suggestions(state: &AppState, server_id: Uuid) -> Result<Vec<WelcomeChannel>> {
    let rows = sqlx::query(
        "SELECT w.channel_id, w.line, c.name, c.kind
         FROM welcome_channels w JOIN channels c ON c.id = w.channel_id
         WHERE w.server_id = ?
         ORDER BY w.position",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    rows.iter()
        .map(|row| {
            let kind: String = row.try_get("kind")?;
            Ok(WelcomeChannel {
                channel_id: routes::uuid_of(row, "channel_id")?,
                name: row.try_get("name")?,
                kind: match kind.as_str() {
                    "announcement" => ChannelKind::Announcement,
                    "forum" => ChannelKind::Forum,
                    _ => ChannelKind::Text,
                },
                line: row.try_get("line")?,
            })
        })
        .collect()
}

/// Whether the caller may view `channel_id`.
async fn can_view(state: &AppState, ctx: &RoleContext, channel_id: Uuid) -> Result<bool> {
    Ok(permissions::channel_permissions(state, ctx, channel_id)
        .await?
        .implies(Permissions::VIEW_CHANNEL))
}

/// The welcome screen as the caller is allowed to see it.
async fn screen_for(state: &AppState, ctx: &RoleContext) -> Result<WelcomeScreen> {
    let server_id = ctx.server_id;
    let row = sqlx::query("SELECT enabled, description FROM welcome_screens WHERE server_id = ?")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    let (enabled, description) = match row {
        Some(row) => (
            row.try_get::<bool, _>("enabled")?,
            row.try_get::<String, _>("description")?,
        ),
        None => (false, String::new()),
    };

    // A disabled screen is a draft: only those who can edit it read it.
    if !enabled && !ctx.permissions.implies(Permissions::MANAGE_SERVER) {
        return Ok(WelcomeScreen {
            server_id,
            enabled,
            description: String::new(),
            channels: Vec::new(),
            show: false,
        });
    }

    let mut channels = Vec::new();
    for channel in suggestions(state, server_id).await? {
        if can_view(state, ctx, channel.channel_id).await? {
            channels.push(channel);
        }
    }
    let pending = sqlx::query("SELECT 1 FROM welcome_pending WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(ctx.user_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .is_some();
    Ok(WelcomeScreen {
        server_id,
        enabled,
        description,
        channels,
        show: enabled && pending,
    })
}

async fn get_welcome(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
) -> Result<Json<WelcomeScreen>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let ctx = context(&state, user.id, server_id).await?;
    Ok(Json(screen_for(&state, &ctx).await?))
}

async fn update_welcome(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
    Json(body): Json<UpdateWelcomeRequest>,
) -> Result<Json<WelcomeScreen>> {
    let server_id = routes::parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ManageServer, server_id, None).await?;
    let ctx = context(&state, user.id, server_id).await?;

    let bad = |message: String| Err(AppError::BadRequest(message));
    let description = body.description.trim();
    if description.chars().count() > MAX_WELCOME_DESCRIPTION {
        return bad(format!(
            "the description must be at most {MAX_WELCOME_DESCRIPTION} characters"
        ));
    }
    if body.enabled && description.is_empty() {
        return bad("write a description before enabling the welcome screen".into());
    }
    if body.channels.len() > MAX_WELCOME_CHANNELS {
        return bad(format!(
            "suggest at most {MAX_WELCOME_CHANNELS} channels on the welcome screen"
        ));
    }

    let mut entries: Vec<(Uuid, String)> = Vec::with_capacity(body.channels.len());
    for suggestion in &body.channels {
        let line = suggestion.line.trim();
        if line.chars().count() > MAX_WELCOME_LINE {
            return bad(format!(
                "a channel's line must be at most {MAX_WELCOME_LINE} characters"
            ));
        }
        if entries.iter().any(|(id, _)| *id == suggestion.channel_id) {
            return bad("a channel is suggested twice".into());
        }
        // The channel must be one of this server's, and one the editor sees.
        permissions::check(
            &state,
            user.id,
            Action::ViewChannel,
            server_id,
            Some(suggestion.channel_id),
        )
        .await?;
        entries.push((suggestion.channel_id, line.to_string()));
    }
    // Suggestions the editor cannot view were never shown to them, so saving
    // the form must not remove them.
    for existing in suggestions(&state, server_id).await? {
        if !can_view(&state, &ctx, existing.channel_id).await? {
            entries.push((existing.channel_id, existing.line));
        }
    }

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO welcome_screens (server_id, enabled, description) VALUES (?, ?, ?)
         ON CONFLICT (server_id) DO UPDATE
         SET enabled = excluded.enabled, description = excluded.description",
    )
    .bind(server_id.to_string())
    .bind(body.enabled)
    .bind(description)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM welcome_channels WHERE server_id = ?")
        .bind(server_id.to_string())
        .execute(&mut *tx)
        .await?;
    for (position, (channel_id, line)) in entries.iter().enumerate() {
        sqlx::query(
            "INSERT INTO welcome_channels (server_id, channel_id, line, position)
             VALUES (?, ?, ?, ?)",
        )
        .bind(server_id.to_string())
        .bind(channel_id.to_string())
        .bind(line)
        .bind(position as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(Json(screen_for(&state, &ctx).await?))
}

async fn dismiss_welcome(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
) -> Result<StatusCode> {
    let server_id = routes::parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;
    forget(&state, server_id, user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}
