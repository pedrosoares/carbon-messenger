//! Activities (ticket #17): embedded games and apps inside a channel.
//!
//! An Activity is a web app (a game or a tool) registered by a developer
//! application and identified by a URL. Members start it in a channel and
//! others join it; it runs in a sandboxed webview on each participant's client.
//!
//! The server's only job is to keep track of who is taking part and to relay
//! messages between the participants. The web app is told the current user's
//! display name and the participant list through a small message bridge, and
//! messages it sends are forwarded to the other participants unchanged. It is
//! never given the user's session token, file access, or access to other
//! channels: every relay frame is authenticated by the socket's token and
//! authorized against the channel before anything is forwarded.

use std::collections::HashMap;

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use carbonis_protocol::{
    Activity, ActivityParticipant, ClientEvent, CreateActivityRequest, RunningActivity, ServerEvent,
};
use sqlx::Row;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    error::{AppError, Result},
    permissions::{self, Action},
    state::AppState,
};

// ---------------------------------------------------------------------------
// In-memory participant registry
// ---------------------------------------------------------------------------

/// Tracks who is taking part in each running Activity.
///
/// Participation is in-memory only: an Activity session lives as long as its
/// participants are connected. The server is the only party that knows the
/// participant list; the web app is told it through the message bridge and
/// never sees tokens or other channels.
#[derive(Default)]
pub struct ActivityRegistry {
    /// (channel_id, activity_id) -> participants, in join order.
    sessions: Mutex<HashMap<(Uuid, Uuid), Vec<ActivityParticipant>>>,
}

impl ActivityRegistry {
    /// Add `participant` to the session, if not already present. Returns the
    /// full participant list and whether this added a new participant.
    pub async fn join(
        &self,
        channel_id: Uuid,
        activity_id: Uuid,
        participant: ActivityParticipant,
    ) -> (Vec<ActivityParticipant>, bool) {
        let mut sessions = self.sessions.lock().await;
        let entry = sessions.entry((channel_id, activity_id)).or_default();
        if entry.iter().any(|p| p.user_id == participant.user_id) {
            return (entry.clone(), false);
        }
        entry.push(participant);
        (entry.clone(), true)
    }

    /// Remove `user_id` from the session. Returns the remaining participants
    /// and whether the session still has anyone in it.
    pub async fn leave(
        &self,
        channel_id: Uuid,
        activity_id: Uuid,
        user_id: Uuid,
    ) -> (Vec<ActivityParticipant>, bool) {
        let mut sessions = self.sessions.lock().await;
        if let Some(entry) = sessions.get_mut(&(channel_id, activity_id)) {
            let before = entry.len();
            entry.retain(|p| p.user_id != user_id);
            if entry.len() != before {
                if entry.is_empty() {
                    sessions.remove(&(channel_id, activity_id));
                    return (Vec::new(), false);
                }
                return (entry.clone(), true);
            }
        }
        (Vec::new(), false)
    }

    /// The current participants of a session, in join order.
    pub async fn participants(
        &self,
        channel_id: Uuid,
        activity_id: Uuid,
    ) -> Vec<ActivityParticipant> {
        self.sessions
            .lock()
            .await
            .get(&(channel_id, activity_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `user_id` is taking part in the session.
    pub async fn is_participant(&self, channel_id: Uuid, activity_id: Uuid, user_id: Uuid) -> bool {
        self.participants(channel_id, activity_id)
            .await
            .iter()
            .any(|p| p.user_id == user_id)
    }

    /// Every session running in `channel_id`, as `(activity_id, participants)`.
    pub async fn sessions_for_channel(
        &self,
        channel_id: Uuid,
    ) -> Vec<(Uuid, Vec<ActivityParticipant>)> {
        self.sessions
            .lock()
            .await
            .iter()
            .filter(|((ch, _), _)| *ch == channel_id)
            .map(|((_, act), parts)| (*act, parts.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// REST
// ---------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/activities",
            get(list_activities).post(create_activity),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/activities",
            get(list_channel_activities),
        )
        .route("/activities/example", get(example_activity))
        .with_state(state)
}

/// Every Activity registered on this server. Any signed-in member may see the
/// catalogue; starting one is gated by the channel's permissions.
async fn list_activities(
    State(state): State<AppState>,
    _user: crate::auth::AuthUser,
) -> Result<Json<Vec<Activity>>> {
    let rows = sqlx::query(
        "SELECT a.id, a.name, a.url, a.description, a.created_by, a.created_at,
                u.username AS creator_name
         FROM activities a
         LEFT JOIN users u ON u.id = a.created_by
         ORDER BY a.created_at",
    )
    .fetch_all(&state.db)
    .await?;

    let out = rows
        .iter()
        .map(|row| {
            let created_by = row
                .try_get::<Option<String>, _>("created_by")
                .ok()
                .flatten()
                .and_then(|s| Uuid::parse_str(&s).ok());
            Ok(Activity {
                id: row_activity_id(row)?,
                name: row.try_get("name").map_err(AppError::Internal)?,
                url: row.try_get("url").map_err(AppError::Internal)?,
                description: row.try_get("description").map_err(AppError::Internal)?,
                created_by: created_by.unwrap_or_default(),
                created_by_name: row
                    .try_get::<Option<String>, _>("creator_name")
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| "Carbon Messenger".to_string()),
                created_at: row.try_get("created_at").map_err(AppError::Internal)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Json(out))
}

/// Register a new Activity (a web app) so members can run it in a channel.
///
/// Only `http`/`https` URLs are accepted: the webview must never be pointed at
/// `file:`, `javascript:` or other schemes that could reach the user's disk.
async fn create_activity(
    State(state): State<AppState>,
    user: crate::auth::AuthUser,
    Json(body): Json<CreateActivityRequest>,
) -> Result<(StatusCode, Json<Activity>)> {
    let name = body.name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(AppError::BadRequest("name must be 1-64 characters".into()));
    }
    let url = body.url.trim();
    if !is_safe_url(url) {
        return Err(AppError::BadRequest(
            "url must be an http or https URL".into(),
        ));
    }
    let description = body.description.trim();
    if description.len() > 512 {
        return Err(AppError::BadRequest("description too long".into()));
    }

    let id = Uuid::new_v4();
    let now = crate::auth::now_ms();
    sqlx::query(
        "INSERT INTO activities (id, name, url, description, created_by, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(url)
    .bind(description)
    .bind(user.id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(Activity {
            id,
            name: name.to_string(),
            url: url.to_string(),
            description: description.to_string(),
            created_by: user.id,
            created_by_name: user.username.clone(),
            created_at: now,
        }),
    ))
}

/// The Activities currently running in a channel, with their participants.
/// Requires [`Permissions::VIEW_CHANNEL`], so a member who cannot see the
/// channel cannot learn that an Activity is running in it.
async fn list_channel_activities(
    State(state): State<AppState>,
    user: crate::auth::AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<RunningActivity>>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;

    let sessions = state.activities.sessions_for_channel(channel_id).await;
    let mut out = Vec::with_capacity(sessions.len());
    for (activity_id, participants) in sessions {
        if let Some(activity) = load_activity(&state, activity_id).await? {
            out.push(RunningActivity {
                activity,
                participants,
            });
        }
    }
    Ok(Json(out))
}

/// Load one Activity by id, or `None` if it was removed.
async fn load_activity(state: &AppState, id: Uuid) -> Result<Option<Activity>> {
    let row = sqlx::query(
        "SELECT a.id, a.name, a.url, a.description, a.created_by, a.created_at,
                u.username AS creator_name
         FROM activities a
         LEFT JOIN users u ON u.id = a.created_by
         WHERE a.id = ?",
    )
    .bind(id.to_string())
    .fetch_optional(&state.db)
    .await?;

    let Some(row) = row else { return Ok(None) };
    let created_by = row
        .try_get::<Option<String>, _>("created_by")
        .ok()
        .flatten()
        .and_then(|s| Uuid::parse_str(&s).ok());
    Ok(Some(Activity {
        id: row_activity_id(&row)?,
        name: row.try_get("name").map_err(AppError::Internal)?,
        url: row.try_get("url").map_err(AppError::Internal)?,
        description: row.try_get("description").map_err(AppError::Internal)?,
        created_by: created_by.unwrap_or_default(),
        created_by_name: row
            .try_get::<Option<String>, _>("creator_name")
            .ok()
            .flatten()
            .unwrap_or_else(|| "Carbon Messenger".to_string()),
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    }))
}

/// Only `http` and `https` URLs may be loaded in the sandboxed webview.
fn is_safe_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn parse_uuid(s: &str) -> Result<Uuid> {
    Uuid::parse_str(s).map_err(|_| AppError::BadRequest("invalid id".into()))
}

/// The `id` column of an activity row, parsed as a UUID.
fn row_activity_id(row: &sqlx::sqlite::SqliteRow) -> Result<Uuid> {
    let s: String = row.try_get("id").map_err(AppError::Internal)?;
    Uuid::parse_str(&s)
        .map_err(|_| AppError::Internal(sqlx::Error::Protocol("bad activity id".into())))
}

// ---------------------------------------------------------------------------
// WebSocket relay
// ---------------------------------------------------------------------------

/// Handle one client frame on an authenticated socket.
///
/// `user_id`/`username` come from the socket's token. Every frame is checked
/// against the channel before anything is forwarded, so a member who cannot
/// see the channel can neither join nor post into its Activities.
pub async fn handle_client_event(
    state: &AppState,
    user_id: Uuid,
    username: &str,
    event: ClientEvent,
) {
    match event {
        ClientEvent::ActivityJoin {
            channel_id,
            activity_id,
        } => {
            // The channel must exist in some server, and the user must be able
            // to view it. Resolve the server from the channel.
            let Some(server_id) = channel_server(state, channel_id).await else {
                return;
            };
            if permissions::check(
                state,
                user_id,
                Action::ViewChannel,
                server_id,
                Some(channel_id),
            )
            .await
            .is_err()
            {
                return;
            }
            if permissions::require_not_timed_out(state, user_id, server_id)
                .await
                .is_err()
            {
                return;
            }
            // The Activity must exist.
            let Some(activity) = load_activity(state, activity_id).await.ok().flatten() else {
                return;
            };

            let participant = ActivityParticipant {
                user_id,
                username: username.to_string(),
            };
            let (participants, was_new) = state
                .activities
                .join(channel_id, activity_id, participant)
                .await;

            // Tell every participant (including the joiner) so the list stays
            // in sync. The first joiner "starts" the Activity.
            let event_kind = if was_new && participants.len() == 1 {
                ServerEvent::ActivityStarted {
                    server_id,
                    channel_id,
                    activity: activity.clone(),
                    participants: participants.clone(),
                }
            } else {
                ServerEvent::ActivityJoined {
                    server_id,
                    channel_id,
                    activity_id,
                    participant: ActivityParticipant {
                        user_id,
                        username: username.to_string(),
                    },
                    participants: participants.clone(),
                }
            };
            for p in &participants {
                state.hub.send_to_user(p.user_id, event_kind.clone()).await;
            }
        }
        ClientEvent::ActivityLeave {
            channel_id,
            activity_id,
        } => {
            let Some(server_id) = channel_server(state, channel_id).await else {
                return;
            };
            if permissions::check(
                state,
                user_id,
                Action::ViewChannel,
                server_id,
                Some(channel_id),
            )
            .await
            .is_err()
            {
                return;
            }
            let (participants, _still_running) = state
                .activities
                .leave(channel_id, activity_id, user_id)
                .await;
            for p in &participants {
                state
                    .hub
                    .send_to_user(
                        p.user_id,
                        ServerEvent::ActivityLeft {
                            server_id,
                            channel_id,
                            activity_id,
                            user_id,
                        },
                    )
                    .await;
            }
        }
        ClientEvent::ActivityMessage {
            channel_id,
            activity_id,
            payload,
        } => {
            let Some(server_id) = channel_server(state, channel_id).await else {
                return;
            };
            if permissions::check(
                state,
                user_id,
                Action::ViewChannel,
                server_id,
                Some(channel_id),
            )
            .await
            .is_err()
            {
                return;
            }
            if permissions::require_not_timed_out(state, user_id, server_id)
                .await
                .is_err()
            {
                return;
            }
            // Only participants may post into the Activity.
            if !state
                .activities
                .is_participant(channel_id, activity_id, user_id)
                .await
            {
                return;
            }
            let from = ActivityParticipant {
                user_id,
                username: username.to_string(),
            };
            let participants = state.activities.participants(channel_id, activity_id).await;
            for p in &participants {
                if p.user_id == user_id {
                    continue; // don't echo back to the sender
                }
                state
                    .hub
                    .send_to_user(
                        p.user_id,
                        ServerEvent::ActivityMessage {
                            server_id,
                            channel_id,
                            activity_id,
                            from: from.clone(),
                            payload: payload.clone(),
                        },
                    )
                    .await;
            }
        }
    }
}

/// The server a channel belongs to, or `None` if it does not exist.
async fn channel_server(state: &AppState, channel_id: Uuid) -> Option<Uuid> {
    sqlx::query("SELECT server_id FROM channels WHERE id = ?")
        .bind(channel_id.to_string())
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .and_then(|row| {
            row.try_get::<String, _>("server_id")
                .ok()
                .and_then(|s| Uuid::parse_str(&s).ok())
        })
}

// ---------------------------------------------------------------------------
// The built-in example activity
// ---------------------------------------------------------------------------

/// Serve the built-in example Activity: a shared drawing canvas.
///
/// It is a single self-contained HTML page. It talks to the host through the
/// `window.carbonis` bridge the client injects (see the client's activity
/// window); when opened without the bridge it still renders, so it can be
/// previewed in a plain browser.
async fn example_activity() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("../activities/example.html"),
    )
        .into_response()
}
