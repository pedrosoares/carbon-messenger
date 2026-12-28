//! Incoming webhooks (ticket #16).
//!
//! A webhook is a channel-scoped secret address that lets an external service
//! (a CI job, a GitHub integration, ...) post into a channel without an
//! account. A member with [`Permissions::MANAGE_WEBHOOKS`] creates one for a
//! channel and is handed its address once; the address is
//! `POST /api/webhooks/{token}` with a JSON body of
//! [`WebhookMessageRequest`]. A post becomes an ordinary message in the
//! channel — marked as coming from a webhook, shown under the webhook's
//! display name — and fans out live to the members who can see the channel.
//!
//! The address can be revoked at any time; a revoked address refuses posts.
//! Posts are size-limited (the body cap plus the message length rules) and
//! rate-limited per webhook.
//!
//! The same address also takes GitHub's webhook requests (see
//! [`crate::github`]). A webhook created with a secret accepts only signed
//! posts.

use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{to_bytes, Body},
    extract::{FromRequest, Path, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use carbonis_protocol::{
    CreateWebhookRequest, Message, ServerEvent, Webhook, WebhookMessageRequest,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{self, now_ms, AuthUser},
    error::{AppError, Result},
    github,
    permissions::{self, Action},
    routes,
    state::AppState,
};

/// The largest webhook post body accepted, in bytes. The message text is
/// capped at [`routes::MAX_MESSAGE_LEN`] characters and the display name at
/// [`MAX_WEBHOOK_NAME_LEN`], so this leaves room for the JSON envelope.
const MAX_BODY_BYTES: usize = 16 * 1024;

/// The largest GitHub request accepted, in bytes. Its payloads describe whole
/// repositories and commit lists, far more than what ends up in the message.
const MAX_GITHUB_BODY_BYTES: usize = 5 * 1024 * 1024;

/// The longest signing secret a webhook may have.
const MAX_SECRET_LEN: usize = 256;

/// The longest display name a post may carry.
const MAX_WEBHOOK_NAME_LEN: usize = 80;

/// At most this many posts per [`RATE_LIMIT_WINDOW`], per webhook.
const RATE_LIMIT_MAX: usize = 5;

/// The rate-limit window.
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(5);

/// Per-webhook rate limiting: token -> the times of its recent posts.
static RATE_LIMITS: LazyLock<Mutex<HashMap<String, VecDeque<Instant>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/webhooks",
            get(list_webhooks).post(create_webhook),
        )
        .route(
            "/api/servers/{server_id}/webhooks/{webhook_id}",
            delete(revoke_webhook),
        )
        .route("/api/webhooks/{token}", post(webhook_post))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

const WEBHOOK_SELECT: &str = "SELECT id, channel_id, name, created_by, created_at, revoked_at";

fn row_to_webhook(
    row: &sqlx::sqlite::SqliteRow,
    server_id: Uuid,
    token: Option<String>,
) -> Result<Webhook> {
    let revoked_at: Option<i64> = row.try_get("revoked_at").map_err(AppError::Internal)?;
    Ok(Webhook {
        id: routes::uuid_of(row, "id")?,
        channel_id: routes::uuid_of(row, "channel_id")?,
        server_id,
        name: row.try_get("name").map_err(AppError::Internal)?,
        created_by: routes::uuid_of(row, "created_by")?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        revoked: revoked_at.is_some(),
        token,
    })
}

/// Whether `token` may post now: at most [`RATE_LIMIT_MAX`] posts per
/// [`RATE_LIMIT_WINDOW`]. Records this post when allowed.
fn check_rate_limit(token: &str) -> bool {
    let now = Instant::now();
    let mut limits = RATE_LIMITS.lock().unwrap_or_else(|e| e.into_inner());

    // Keep the map from growing without bound: drop entries whose posts have
    // all left the window.
    if limits.len() > 1_000 {
        limits.retain(|_, hits| {
            hits.back()
                .is_some_and(|t| now.duration_since(*t) < RATE_LIMIT_WINDOW)
        });
    }

    let hits = limits.entry(token.to_string()).or_default();
    hits.retain(|t| now.duration_since(*t) < RATE_LIMIT_WINDOW);
    if hits.len() >= RATE_LIMIT_MAX {
        return false;
    }
    hits.push_back(now);
    true
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        const MARK: &str = "…";
        let mut end = max - MARK.len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(MARK);
    }
    text
}

// ---------------------------------------------------------------------------
// management endpoints (authenticated, permission-checked)
// ---------------------------------------------------------------------------

/// Create a webhook for a channel. The address (token) is returned once,
/// here; the list endpoint never shows it again.
async fn create_webhook(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<CreateWebhookRequest>,
) -> Result<(StatusCode, Json<Webhook>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ManageWebhooks,
        server_id,
        Some(channel_id),
    )
    .await?;

    let name = routes::clean_name(&body.name)
        .ok_or_else(|| AppError::BadRequest("webhook name must be 1-64 characters".into()))?;
    if let Some(secret) = &body.secret {
        if secret.is_empty() || secret.len() > MAX_SECRET_LEN {
            return Err(AppError::BadRequest(format!(
                "webhook secret must be 1-{MAX_SECRET_LEN} characters"
            )));
        }
    }

    let id = Uuid::new_v4();
    let token = auth::generate_token();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO webhooks (id, channel_id, name, token, created_by, created_at, secret)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(channel_id.to_string())
    .bind(&name)
    .bind(&token)
    .bind(user.id.to_string())
    .bind(now)
    .bind(&body.secret)
    .execute(&state.db)
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(Webhook {
            id,
            channel_id,
            server_id,
            name,
            created_by: user.id,
            created_at: now,
            revoked: false,
            token: Some(token),
        }),
    ))
}

/// The webhooks of one channel, oldest first. The tokens are not returned:
/// only the create endpoint hands them out.
async fn list_webhooks(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<Webhook>>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::ManageWebhooks,
        server_id,
        Some(channel_id),
    )
    .await?;

    let rows = sqlx::query(&format!(
        "{WEBHOOK_SELECT} FROM webhooks WHERE channel_id = ? ORDER BY created_at, rowid"
    ))
    .bind(channel_id.to_string())
    .fetch_all(&state.db)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(row_to_webhook(row, server_id, None)?);
    }
    Ok(Json(out))
}

/// Revoke a webhook: its address refuses posts from now on.
async fn revoke_webhook(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, webhook_id)): Path<(String, String)>,
) -> Result<Json<Webhook>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let webhook_id = routes::parse_uuid(&webhook_id)?;

    let row = sqlx::query(&format!("{WEBHOOK_SELECT} FROM webhooks WHERE id = ?"))
        .bind(webhook_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;

    // The webhook must belong to a channel of this server.
    let channel_id = routes::uuid_of(&row, "channel_id")?;
    let in_server: Option<i64> =
        sqlx::query("SELECT 1 FROM channels WHERE id = ? AND server_id = ?")
            .bind(channel_id.to_string())
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
    if in_server.is_none() {
        return Err(AppError::NotFound);
    }

    // Check against the webhook's channel so channel overrides apply.
    permissions::check(
        &state,
        user.id,
        Action::ManageWebhooks,
        server_id,
        Some(channel_id),
    )
    .await?;

    sqlx::query("UPDATE webhooks SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
        .bind(now_ms())
        .bind(webhook_id.to_string())
        .execute(&state.db)
        .await?;

    let webhook = row_to_webhook(&row, server_id, None)?;
    Ok(Json(Webhook {
        revoked: true,
        ..webhook
    }))
}

// ---------------------------------------------------------------------------
// the public post endpoint
// ---------------------------------------------------------------------------

/// Post into a channel through a webhook address. No session: the token in
/// the path is the credential. An unknown token is a 404, so the endpoint
/// does not confirm which tokens exist.
///
/// A request with an `X-GitHub-Event` header is read as GitHub's: `201` with
/// the message for a supported event, `204` with nothing posted otherwise.
async fn webhook_post(
    State(state): State<AppState>,
    Path(token): Path<String>,
    request: Request,
) -> Result<Response> {
    let row = sqlx::query(
        "SELECT w.id, w.channel_id, w.name, w.created_by, w.created_at, w.revoked_at,
                w.secret, c.server_id, c.kind
         FROM webhooks w JOIN channels c ON c.id = w.channel_id
         WHERE w.token = ?",
    )
    .bind(&token)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;

    let revoked_at: Option<i64> = row.try_get("revoked_at").map_err(AppError::Internal)?;
    if revoked_at.is_some() {
        return Err(AppError::Denied("this webhook has been revoked".into()));
    }

    let webhook_id = routes::uuid_of(&row, "id")?;
    let channel_id = routes::uuid_of(&row, "channel_id")?;
    let server_id = routes::uuid_of(&row, "server_id")?;
    let author_id = routes::uuid_of(&row, "created_by")?;
    let webhook_name: String = row.try_get("name").map_err(AppError::Internal)?;

    let (parts, body) = request.into_parts();
    let github_event = header_str(&parts.headers, github::EVENT_HEADER).map(str::to_owned);
    let limit = if github_event.is_some() {
        MAX_GITHUB_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    };
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| AppError::PayloadTooLarge(format!("the limit is {limit} bytes")))?;

    // The signature covers every post, not only GitHub's: otherwise leaving
    // the event header out would get around the secret.
    let secret: Option<String> = row.try_get("secret").map_err(AppError::Internal)?;
    if let Some(secret) = secret {
        let signature = header_str(&parts.headers, github::SIGNATURE_HEADER);
        if !github::verify_signature(&secret, &bytes, signature) {
            return Err(AppError::Denied("missing or wrong signature".into()));
        }
    }

    let body = match &github_event {
        Some(event) => {
            let content = github::message_for(event, &bytes).map_err(|_| {
                let json = header_str(&parts.headers, header::CONTENT_TYPE.as_str())
                    .is_some_and(|t| t.starts_with("application/json"));
                AppError::BadRequest(if json {
                    format!("unreadable GitHub {event} payload")
                } else {
                    "set the GitHub webhook's content type to application/json".into()
                })
            })?;
            let Some(content) = content else {
                return Ok(StatusCode::NO_CONTENT.into_response());
            };
            WebhookMessageRequest {
                content: truncate(content, routes::MAX_MESSAGE_LEN),
                username: None,
            }
        }
        None => {
            let request = Request::from_parts(parts, Body::from(bytes));
            match Json::<WebhookMessageRequest>::from_request(request, &state).await {
                Ok(Json(body)) => body,
                Err(rejection) => return Ok(rejection.into_response()),
            }
        }
    };

    let kind: String = row.try_get("kind").map_err(AppError::Internal)?;
    if kind == "forum" {
        return Err(AppError::BadRequest(
            "webhooks cannot post into a forum channel".into(),
        ));
    }

    // The message is attributed to the webhook's creator, so a timed-out
    // creator may not post through their webhook either (NFR-2): every way
    // to speak in a server goes through this check.
    permissions::require_not_timed_out(&state, author_id, server_id).await?;

    // Size limits: the message text and the display name.
    let content = body.content.trim();
    if content.is_empty() || content.len() > routes::MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            routes::MAX_MESSAGE_LEN
        )));
    }

    // AutoMod filters (ticket #13): a webhook post is a way to speak in the
    // server, so it goes through the same filters as a normal message.
    crate::automod::check_message(&state, server_id, author_id, content).await?;

    let display_name = match body.username.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => {
            if name.len() > MAX_WEBHOOK_NAME_LEN {
                return Err(AppError::BadRequest(format!(
                    "username must be 1-{MAX_WEBHOOK_NAME_LEN} characters"
                )));
            }
            name.to_string()
        }
        _ => webhook_name.clone(),
    };

    // Rate limit: at most a few posts per window, per webhook.
    if !check_rate_limit(&token) {
        return Err(AppError::TooManyRequests);
    }

    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, reply_to, created_at, webhook_id, webhook_name)
         VALUES (?, ?, ?, NULL, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(author_id.to_string())
    .bind(content)
    .bind(now)
    .bind(webhook_id.to_string())
    .bind(&display_name)
    .execute(&state.db)
    .await?;
    let message_id = result.last_insert_rowid();

    let message = Message {
        id: message_id,
        channel_id,
        author_id,
        author_name: display_name,
        content: content.to_string(),
        created_at: now,
        reply_to: None,
        reactions: Vec::new(),
        via_webhook: true,
        // Webhook posts carry text only; files are attached through the
        // authenticated message-send flow, not webhooks.
        attachments: Vec::new(),
        forwarded_from: None,
    };

    // Live fan-out to every member of the server, exactly like a normal
    // message: the hub only delivers to members' sockets.
    let members = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &members,
            ServerEvent::MessageCreated {
                server_id,
                channel_id,
                message: message.clone(),
            },
        )
        .await;

    Ok((StatusCode::CREATED, Json(message)).into_response())
}
