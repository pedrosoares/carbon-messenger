//! The server audit log of moderation actions.
//!
//! Every moderation feature writes its entries through [`record`], inside the
//! same transaction as the action itself, so an action can neither happen
//! without being logged nor be logged without happening.

use axum::{
    extract::{Path, Query, State},
    routing::get,
    Json, Router,
};
use carbonis_protocol::{AuditLogEntry, AuditLogResponse, ModerationAction};
use serde::Deserialize;
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes::{parse_uuid, uuid_of},
    state::AppState,
};

/// The longest reason a moderator may give, in characters.
const MAX_REASON_CHARS: usize = 512;

/// How many entries one request returns.
const PAGE_SIZE: usize = 50;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/servers/{id}/audit-log", get(list_audit_log))
        .with_state(state)
}

/// Trim the reason a moderator gave; a blank one counts as none. Call this
/// before acting, so a refused reason leaves nothing half done.
pub fn clean_reason(reason: Option<String>) -> Result<Option<String>> {
    let reason = reason
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty());
    match reason {
        Some(r) if r.chars().count() > MAX_REASON_CHARS => Err(AppError::BadRequest(format!(
            "a reason may be at most {MAX_REASON_CHARS} characters"
        ))),
        reason => Ok(reason),
    }
}

/// Add one entry to a server's audit log: `actor_id` did `action` to
/// `target_id`, now. `reason` comes from [`clean_reason`].
pub async fn record(
    db: &mut SqliteConnection,
    server_id: Uuid,
    action: ModerationAction,
    actor_id: Uuid,
    target_id: Uuid,
    reason: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (server_id, action, actor_id, target_id, reason, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(server_id.to_string())
    .bind(action.as_str())
    .bind(actor_id.to_string())
    .bind(target_id.to_string())
    .bind(reason)
    .bind(now_ms())
    .execute(db)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
struct AuditLogQuery {
    /// Only entries older than the one with this id.
    before: Option<i64>,
}

/// A server's audit log, newest first. Needs View Audit Log.
async fn list_audit_log(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Query(query): Query<AuditLogQuery>,
) -> Result<Json<AuditLogResponse>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewAuditLog, server_id, None).await?;

    let rows = sqlx::query(
        "SELECT l.id, l.action, l.actor_id, l.target_id, l.reason, l.created_at,
                a.username AS actor_name, t.username AS target_name
         FROM audit_log l
         LEFT JOIN users a ON a.id = l.actor_id
         LEFT JOIN users t ON t.id = l.target_id
         WHERE l.server_id = ? AND l.id < ?
         ORDER BY l.id DESC LIMIT ?",
    )
    .bind(server_id.to_string())
    .bind(query.before.unwrap_or(i64::MAX))
    // One more than a page, to tell whether older entries exist.
    .bind(PAGE_SIZE as i64 + 1)
    .fetch_all(&state.db)
    .await?;

    let mut entries = Vec::with_capacity(rows.len().min(PAGE_SIZE));
    for row in rows.iter().take(PAGE_SIZE) {
        let action: String = row.try_get("action")?;
        let name = |column: &str| -> Result<String> {
            Ok(row
                .try_get::<Option<String>, _>(column)?
                .unwrap_or_else(|| "unknown user".into()))
        };
        entries.push(AuditLogEntry {
            id: row.try_get("id")?,
            action: ModerationAction::parse(&action).ok_or_else(|| {
                AppError::Internal(sqlx::Error::Protocol(format!("unknown action {action}")))
            })?,
            actor_id: uuid_of(row, "actor_id")?,
            actor_name: name("actor_name")?,
            target_id: uuid_of(row, "target_id")?,
            target_name: name("target_name")?,
            reason: row.try_get("reason")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(Json(AuditLogResponse {
        entries,
        has_more: rows.len() > PAGE_SIZE,
    }))
}
