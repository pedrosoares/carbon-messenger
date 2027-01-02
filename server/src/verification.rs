//! Server verification levels (ticket #31).
//!
//! A server owner picks a verification level that new members must meet before
//! they may post. The level is stored on the server row and enforced on the
//! server for every message a member posts, so a direct API call cannot
//! bypass it (NFR-2). A member who does not meet the level is refused and is
//! told why.
//!
//! Three levels are supported:
//!
//! - `none` — anyone may post (the default).
//! - `account_age` — the account must be at least `duration_secs` old.
//! - `membership` — the member must have been in the server for at least
//!   `duration_secs`.
//!
//! The server owner is always exempt, and so is any member who holds a role:
//! giving someone a role is an explicit act of trust by the owner or a
//! moderator, so it lifts the verification requirement for that member.

use axum::{
    extract::{Path, State},
    routing::put,
    Json, Router,
};
use carbonis_protocol::{Server, UpdateVerificationRequest, VerificationLevel};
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
            "/api/servers/{server_id}/verification",
            put(update_verification),
        )
        .with_state(state)
}

/// The largest verification duration, in seconds (ten years). Bounds the value
/// so a nonsensical duration cannot be stored.
const MAX_DURATION_SECS: i64 = 315_360_000;

/// Map a stored level string to a [`VerificationLevel`]. Unknown values fall
/// back to [`VerificationLevel::None`] so a bad row never locks a server.
pub(crate) fn parse_level(s: &str) -> VerificationLevel {
    match s {
        "account_age" => VerificationLevel::AccountAge,
        "membership" => VerificationLevel::Membership,
        _ => VerificationLevel::None,
    }
}

/// Map a [`VerificationLevel`] to the string stored in the database.
pub(crate) fn level_str(level: VerificationLevel) -> &'static str {
    match level {
        VerificationLevel::None => "none",
        VerificationLevel::AccountAge => "account_age",
        VerificationLevel::Membership => "membership",
    }
}

/// Format a duration in seconds the way the blocked-member reason shows it.
fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let seconds = secs % 60;

    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days} day{}", if days == 1 { "" } else { "s" }));
    }
    if hours > 0 {
        parts.push(format!("{hours} hour{}", if hours == 1 { "" } else { "s" }));
    }
    if minutes > 0 {
        parts.push(format!(
            "{minutes} minute{}",
            if minutes == 1 { "" } else { "s" }
        ));
    }
    if seconds > 0 && parts.is_empty() {
        parts.push(format!(
            "{seconds} second{}",
            if seconds == 1 { "" } else { "s" }
        ));
    }
    if parts.is_empty() {
        return "0 seconds".to_string();
    }
    parts.join(", ")
}

// ---------------------------------------------------------------------------
// management endpoint (authenticated, permission-checked)
// ---------------------------------------------------------------------------

/// Change the server's verification level. The owner (or a member holding
/// `MANAGE_SERVER`) picks the level new members must meet before posting.
///
/// Returns the updated server so the client can refresh its view, and pushes a
/// [`ServerEvent::ServerUpdated`] to every member.
async fn update_verification(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
    Json(body): Json<UpdateVerificationRequest>,
) -> Result<Json<Server>> {
    let server_id = routes::parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ManageServer, server_id, None).await?;

    // The duration is only meaningful for the two timed levels; it must be a
    // positive number of seconds there and is reset to 0 for `none`.
    let duration_secs = match body.level {
        VerificationLevel::None => 0,
        VerificationLevel::AccountAge | VerificationLevel::Membership => {
            if body.duration_secs <= 0 {
                return Err(AppError::BadRequest(
                    "duration_secs must be a positive number of seconds".into(),
                ));
            }
            if body.duration_secs > MAX_DURATION_SECS {
                return Err(AppError::BadRequest(format!(
                    "duration_secs must be at most {MAX_DURATION_SECS}"
                )));
            }
            body.duration_secs
        }
    };

    sqlx::query(
        "UPDATE servers SET verification_level = ?, verification_duration_secs = ? WHERE id = ?",
    )
    .bind(level_str(body.level))
    .bind(duration_secs)
    .bind(server_id.to_string())
    .execute(&state.db)
    .await?;

    Ok(Json(announce_server(&state, server_id).await?))
}

/// Tell every member about the server's changed settings, so their view of it
/// stays in sync. Returns the server as it is now.
pub(crate) async fn announce_server(state: &AppState, server_id: Uuid) -> Result<Server> {
    let server = load_server(state, server_id).await?;
    let members = permissions::member_ids(state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &members,
            carbonis_protocol::ServerEvent::ServerUpdated {
                server_id,
                server: server.clone(),
            },
        )
        .await;
    Ok(server)
}

/// Load one server row and build a [`Server`].
async fn load_server(state: &AppState, server_id: Uuid) -> Result<Server> {
    let row = sqlx::query(
        "SELECT id, name, owner_id, created_at, verification_level, verification_duration_secs, icon_stored_name
         FROM servers WHERE id = ?",
    )
    .bind(server_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    routes::row_to_server(&row)
}

// ---------------------------------------------------------------------------
// enforcement
// ---------------------------------------------------------------------------

/// Check whether `user_id` meets the server's verification level and may post.
///
/// Returns `Ok(())` when the member may post, or `Err(Denied(reason))` when
/// they do not meet the level, with a reason that tells them why. Callers must
/// run this before storing a message so a direct API call cannot bypass it.
///
/// The server owner and any member who holds a role are exempt.
pub async fn check_can_post(state: &AppState, server_id: Uuid, user_id: Uuid) -> Result<()> {
    let server = sqlx::query(
        "SELECT owner_id, verification_level, verification_duration_secs FROM servers WHERE id = ?",
    )
    .bind(server_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;

    let owner_id: String = server.try_get("owner_id").unwrap_or_default();
    let level = parse_level(
        &server
            .try_get::<String, _>("verification_level")
            .unwrap_or_default(),
    );
    let duration_secs: i64 = server.try_get("verification_duration_secs").unwrap_or(0);

    // No verification required.
    if level == VerificationLevel::None {
        return Ok(());
    }

    // The owner is always exempt.
    if owner_id == user_id.to_string() {
        return Ok(());
    }

    // A member who holds a role is exempt: assigning a role is an explicit act
    // of trust by the owner or a moderator.
    let role_ids = permissions::member_role_ids(state, server_id, user_id).await;
    if !role_ids.is_empty() {
        return Ok(());
    }

    let now = now_ms();
    let required_ms = duration_secs.saturating_mul(1000);

    match level {
        VerificationLevel::AccountAge => {
            let created_at: i64 = sqlx::query("SELECT created_at FROM users WHERE id = ?")
                .bind(user_id.to_string())
                .fetch_optional(&state.db)
                .await?
                .and_then(|r| r.try_get::<i64, _>("created_at").ok())
                .unwrap_or(0);
            let age_ms = now.saturating_sub(created_at);
            if age_ms < required_ms {
                return Err(AppError::Denied(format!(
                    "this server requires accounts to be at least {} old before posting; your account is not old enough yet",
                    format_duration(duration_secs)
                )));
            }
        }
        VerificationLevel::Membership => {
            let joined_at: i64 = sqlx::query(
                "SELECT joined_at FROM server_members WHERE server_id = ? AND user_id = ?",
            )
            .bind(server_id.to_string())
            .bind(user_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .and_then(|r| r.try_get::<i64, _>("joined_at").ok())
            .unwrap_or(0);
            let member_ms = now.saturating_sub(joined_at);
            if member_ms < required_ms {
                return Err(AppError::Denied(format!(
                    "this server requires members to be here for at least {} before posting; you have not been a member long enough yet",
                    format_duration(duration_secs)
                )));
            }
        }
        VerificationLevel::None => {}
    }
    Ok(())
}
