//! The scheduled-event start notice.
//!
//! A background task watches the `events` table and pushes
//! [`ServerEvent::EventStarting`] to the members of every server whose event
//! has just begun. The `notified` column makes the sweep idempotent: an event
//! is announced once, even across a server restart.

use carbonis_protocol::ScheduledEvent;
use sqlx::Row;
use uuid::Uuid;

use crate::{permissions, state::AppState};

/// How often the table is swept.
const TICK: std::time::Duration = std::time::Duration::from_secs(5);
/// Events that started more than this long ago are no longer announced.
const GRACE_MS: i64 = 5 * 60 * 1000;

/// Run forever, sweeping for events that have just started.
pub async fn run(state: AppState) {
    loop {
        tokio::time::sleep(TICK).await;
        if let Err(err) = announce_started(&state).await {
            tracing::warn!(%err, "event start sweep failed");
        }
    }
}

async fn announce_started(state: &AppState) -> sqlx::Result<()> {
    let now = now_ms();
    let rows = sqlx::query(
        "SELECT id, server_id, name, description, starts_at, channel_id, place, created_by, created_at
         FROM events
         WHERE notified = 0 AND starts_at <= ? AND starts_at > ?
         ORDER BY starts_at",
    )
    .bind(now)
    .bind(now - GRACE_MS)
    .fetch_all(&state.db)
    .await?;

    for row in &rows {
        let id: String = row.try_get("id").unwrap_or_default();
        let server_id: String = row.try_get("server_id").unwrap_or_default();
        // Mark first: a crash between the two must not announce twice.
        sqlx::query("UPDATE events SET notified = 1 WHERE id = ?")
            .bind(&id)
            .execute(&state.db)
            .await?;

        let Some(server_uuid) = Uuid::parse_str(&server_id).ok() else {
            continue;
        };
        let event = load_event(state, &id).await;
        let Some(event) = event else { continue };

        let members = permissions::member_ids(state, server_uuid).await;
        state
            .hub
            .send_to_server(
                server_uuid,
                &members,
                carbonis_protocol::ServerEvent::EventStarting {
                    server_id: server_uuid,
                    event,
                },
            )
            .await;
    }
    Ok(())
}

/// Load one event with its interested members, or `None` if it is gone.
pub(crate) async fn load_event(state: &AppState, event_id: &str) -> Option<ScheduledEvent> {
    let row = sqlx::query(
        "SELECT e.id, e.server_id, e.name, e.description, e.starts_at, e.channel_id, e.place,
                e.created_by, e.created_at, u.username AS creator_name
         FROM events e JOIN users u ON u.id = e.created_by
         WHERE e.id = ?",
    )
    .bind(event_id)
    .fetch_optional(&state.db)
    .await
    .ok()??;

    let interested = sqlx::query("SELECT user_id FROM event_interests WHERE event_id = ?")
        .bind(event_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();

    Some(ScheduledEvent {
        id: Uuid::parse_str(&row.try_get::<String, _>("id").unwrap_or_default())
            .unwrap_or_default(),
        server_id: Uuid::parse_str(&row.try_get::<String, _>("server_id").unwrap_or_default())
            .unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        description: row.try_get("description").unwrap_or_default(),
        starts_at: row.try_get("starts_at").unwrap_or(0),
        channel_id: row
            .try_get::<Option<String>, _>("channel_id")
            .ok()
            .flatten()
            .and_then(|s| Uuid::parse_str(&s).ok()),
        place: row.try_get::<Option<String>, _>("place").ok().flatten(),
        created_by: Uuid::parse_str(&row.try_get::<String, _>("created_by").unwrap_or_default())
            .unwrap_or_default(),
        created_by_name: row.try_get("creator_name").unwrap_or_default(),
        created_at: row.try_get("created_at").unwrap_or(0),
        interested: interested
            .iter()
            .filter_map(|r| r.try_get::<String, _>("user_id").ok())
            .filter_map(|s| Uuid::parse_str(&s).ok())
            .collect(),
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
