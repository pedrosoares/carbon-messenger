//! The live WebSocket endpoint.
//!
//! The connection is authenticated before the upgrade happens: an invalid or
//! missing token is refused with 401 and no socket is created. After that,
//! events are only ever pushed to sockets whose owner passed the membership
//! check when the event was produced.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::{SinkExt, StreamExt};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::now_ms,
    state::AppState,
};

use carbonis_protocol::ServerEvent;

#[derive(serde::Deserialize)]
pub struct WsQuery {
    pub token: Option<String>,
}

/// Authenticate the token from the query string. Returns the user id.
async fn authenticate(state: &AppState, token: Option<&str>) -> Option<Uuid> {
    let token = token?;
    let row = sqlx::query(
        "SELECT s.user_id FROM sessions s WHERE s.token = ? AND s.expires_at > ?",
    )
    .bind(token)
    .bind(now_ms())
    .fetch_optional(&state.db)
    .await
    .ok()??;
    let id: String = row.try_get::<String, _>("user_id").ok()?;
    Uuid::parse_str(&id).ok()
}

pub async fn ws_handler(
    State(state): State<AppState>,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let user_id = match authenticate(&state, query.token.as_deref()).await {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(carbonis_protocol::ErrorBody {
                    error: "unauthenticated".into(),
                }),
            )
                .into_response()
        }
    };
    ws.on_upgrade(move |socket| handle_socket(state, socket, user_id))
}

async fn handle_socket(state: AppState, socket: WebSocket, user_id: Uuid) {
    let mut rx = state.hub.register(user_id).await;

    // Tell the client it is live; it may now rely on catch-up + events.
    let _ = state
        .hub
        .send_to_user(user_id, ServerEvent::Ready)
        .await;

    let (mut sink, mut stream) = socket.split();
    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Some(event) => {
                        let json = match serde_json::to_string(&event) {
                            Ok(json) => json,
                            Err(_) => continue,
                        };
                        if sink.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                    // Hub dropped our channel: shut down.
                    None => break,
                }
            }
            msg = stream.next() => {
                match msg {
                    // Client-to-server messages are not used in this ticket;
                    // any frame (including close) just keeps us reading.
                    Some(Ok(_)) => {}
                    // Closed or errored: the client is gone.
                    Some(Err(_)) | None => break,
                }
            }
        }
    }

    state.hub.unregister(user_id, &rx).await;
}