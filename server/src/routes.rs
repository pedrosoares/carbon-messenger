//! REST API. Every handler authenticates through the `AuthUser` extractor and
//! authorizes through [`crate::permissions::check`].

use std::collections::HashMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use carbonis_protocol::{
    AddConversationMemberRequest, AuthResponse, Channel, ChannelKind, ChannelOverride,
    Conversation, ConversationMember, ConversationMessage, ConversationMessagesResponse,
    CreateChannelRequest, CreateEventRequest, CreateGroupRequest, CreateRoleRequest,
    CreateServerRequest, Invite, LoginRequest, Member, MemberTimeout, Message, MessagesResponse,
    ModerationAction, ModerationRequest, MoveRoleRequest, OverrideState, Permissions, Reaction,
    RegisterRequest, ReplyReference, Role, ScheduledEvent, SendMessageRequest, Server,
    ServerDetail, SetChannelOverridesRequest, SetInterestRequest, SetMemberRolesRequest,
    StageSpeakerRequest, StageStartRequest, StageState, StartDmRequest, TimeoutMemberRequest,
    UpdateEventRequest, UpdateRoleRequest, UpdateServerRequest, User, VoiceChannelMembers,
    VoiceMember, VoiceTokenResponse, MAX_SERVER_NAME,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    audit,
    auth::{self, now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    state::AppState,
    uploads::{download_attachment, upload_attachment},
    voice::ParticipantGrant,
    ws,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/register", post(register))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/search", get(search_messages))
        .route("/api/servers", post(create_server).get(list_servers))
        .route("/api/servers/{id}", get(server_detail).patch(update_server))
        .route("/api/servers/{id}/channels", post(create_channel))
        .route(
            "/api/servers/{id}/channels/{channel_id}/messages",
            get(list_messages).post(send_message),
        )
        // File attachments (ticket #21). Upload is multipart and carries a
        // raised body limit so the configured per-file size limit — not axum's
        // default 2 MiB — is what rejects an oversized file.
        .route(
            "/api/servers/{id}/channels/{channel_id}/attachments",
            post(upload_attachment).layer(axum::extract::DefaultBodyLimit::max(
                crate::uploads::upload_body_limit(state.max_upload_bytes),
            )),
        )
        .route("/api/attachments/{attachment_id}", get(download_attachment))
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice-token",
            post(voice_token),
        )
        .route("/api/servers/{id}/voice-members", get(voice_members))
        // Cloudflare Realtime voice backend (ticket #10): SDP relay and the
        // published-microphone list. Used only when that backend is configured.
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice/cloudflare/publish",
            post(crate::voice_cloudflare::publish),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice/cloudflare/publishers",
            get(crate::voice_cloudflare::publishers),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice/cloudflare/subscribe",
            post(crate::voice_cloudflare::subscribe),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice/cloudflare/publish/{source}",
            delete(crate::voice_cloudflare::unpublish),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/voice/cloudflare",
            delete(crate::voice_cloudflare::leave),
        )
        // Stage channels (ticket #11): the live state, raising a hand, and
        // the moderator actions (invite / move back / start / end).
        .route(
            "/api/servers/{id}/channels/{channel_id}/stage",
            get(get_stage_state),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/stage/hand",
            put(set_stage_hand),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/stage/speakers",
            put(set_stage_speaker),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/stage/start",
            post(start_stage),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/stage/end",
            post(end_stage),
        )
        .route(
            "/api/servers/{id}/channels/{channel_id}/messages/{message_id}/reactions/{emoji}",
            put(add_reaction).delete(remove_reaction),
        )
        .route("/api/servers/{id}/invites", post(create_invite))
        .route(
            "/api/servers/{id}/events",
            get(list_events).post(create_event),
        )
        .route(
            "/api/servers/{id}/events/{event_id}",
            patch(update_event).delete(cancel_event),
        )
        .route(
            "/api/servers/{id}/events/{event_id}/interest",
            put(set_event_interest),
        )
        .route(
            "/api/servers/{id}/onboarding",
            get(crate::onboarding::get_onboarding).post(crate::onboarding::create_question),
        )
        .route(
            "/api/servers/{id}/onboarding/{question_id}",
            delete(crate::onboarding::delete_question),
        )
        .route(
            "/api/servers/{id}/onboarding/complete",
            post(crate::onboarding::complete_onboarding),
        )
        .route("/api/servers/{id}/roles", get(list_roles).post(create_role))
        .route(
            "/api/servers/{id}/channels/{channel_id}/overrides",
            get(list_channel_overrides).put(set_channel_overrides),
        )
        .route(
            "/api/servers/{id}/roles/{role_id}",
            patch(update_role).delete(delete_role),
        )
        .route("/api/servers/{id}/roles/{role_id}/move", post(move_role))
        .route(
            "/api/servers/{id}/members/{user_id}/roles",
            put(set_member_roles),
        )
        .route(
            "/api/servers/{id}/members/{user_id}/timeout",
            post(timeout_member).delete(remove_timeout),
        )
        .route("/api/servers/{id}/bans", get(list_bans))
        .route(
            "/api/servers/{id}/bans/{user_id}",
            post(ban_member).delete(unban_member),
        )
        .route("/api/invites/{code}", get(invite_preview))
        .route("/api/invites/{code}/join", post(join_by_invite))
        .route("/api/conversations/dm", post(start_dm))
        .route("/api/conversations/group", post(create_group))
        .route("/api/conversations", get(list_conversations))
        .route(
            "/api/conversations/{id}/messages",
            get(list_conversation_messages).post(send_conversation_message),
        )
        .route(
            "/api/conversations/{id}/members",
            get(list_conversation_members).post(add_conversation_member),
        )
        .route(
            "/api/conversations/{id}/members/me",
            delete(leave_conversation),
        )
        .route("/api/ws", get(ws::ws_handler))
        .with_state(state.clone())
        .merge(crate::announcements::router(state.clone()))
        .merge(crate::audit::router(state.clone()))
        .merge(crate::forum::router(state.clone()))
        .merge(crate::threads::router(state.clone()))
        .merge(crate::bots::router(state.clone()))
        .merge(crate::activities::router(state.clone()))
        .merge(crate::commands::router(state.clone()))
        .merge(crate::automod::router(state.clone()))
        .merge(crate::verification::router(state.clone()))
        .merge(crate::welcome::router(state.clone()))
        .merge(crate::avatars::router(state.clone()))
        .merge(crate::webhooks::router(state))
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Build a [`User`] from a row that selects `id, email, username, created_at`
/// and `avatar_stored_name`.
fn row_to_user(row: &sqlx::sqlite::SqliteRow) -> Result<User> {
    let id = uuid_of(row, "id")?;
    let avatar: Option<String> = row
        .try_get("avatar_stored_name")
        .map_err(AppError::Internal)?;
    Ok(User {
        id,
        email: row.try_get("email").map_err(AppError::Internal)?,
        username: row.try_get("username").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        avatar_url: crate::avatars::avatar_url(id, avatar.as_deref()),
    })
}

pub(crate) fn uuid_of(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Uuid> {
    let s: String = row.try_get(column).map_err(AppError::Internal)?;
    Uuid::parse_str(&s)
        .map_err(|_| AppError::Internal(sqlx::Error::Protocol(format!("bad uuid in {column}"))))
}

/// Build a [`Server`] from a row that selects the server columns and
/// `icon_stored_name` (ticket #69).
pub(crate) fn row_to_server(row: &sqlx::sqlite::SqliteRow) -> Result<Server> {
    let id = uuid_of(row, "id")?;
    let icon: Option<String> = row
        .try_get("icon_stored_name")
        .map_err(AppError::Internal)?;
    Ok(Server {
        id,
        name: row.try_get("name").map_err(AppError::Internal)?,
        owner_id: uuid_of(row, "owner_id")?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        verification_level: crate::verification::parse_level(
            &row.try_get::<String, _>("verification_level")
                .unwrap_or_default(),
        ),
        verification_duration_secs: row.try_get("verification_duration_secs").unwrap_or(0),
        icon_url: crate::avatars::icon_url(id, icon.as_deref()),
    })
}

fn row_to_channel(row: &sqlx::sqlite::SqliteRow) -> Result<Channel> {
    let kind: String = row.try_get("kind").map_err(AppError::Internal)?;
    Ok(Channel {
        id: uuid_of(row, "id")?,
        server_id: uuid_of(row, "server_id")?,
        name: row.try_get("name").map_err(AppError::Internal)?,
        kind: match kind.as_str() {
            "text" => ChannelKind::Text,
            "voice" => ChannelKind::Voice,
            "announcement" => ChannelKind::Announcement,
            "forum" => ChannelKind::Forum,
            "stage" => ChannelKind::Stage,
            other => {
                return Err(AppError::Internal(sqlx::Error::Protocol(format!(
                    "unknown channel kind {other}"
                ))))
            }
        },
        position: row.try_get("position").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    })
}

/// How many characters of the parent message a reply quotes.
const REPLY_EXCERPT_CHARS: usize = 100;

/// Truncate `text` to at most `REPLY_EXCERPT_CHARS` characters, on a char
/// boundary, marking the cut with an ellipsis.
fn excerpt(text: &str) -> String {
    if text.chars().count() <= REPLY_EXCERPT_CHARS {
        return text.to_string();
    }
    let mut cut = text
        .char_indices()
        .nth(REPLY_EXCERPT_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text[..cut].to_string();
    out.push('…');
    out
}

pub(crate) fn row_to_message(row: &sqlx::sqlite::SqliteRow) -> Result<Message> {
    // The parent quote comes from a LEFT JOIN on the replied-to message and
    // its author. When `reply_to` is set but the parent is gone (deleted),
    // the joined columns are NULL and the reply renders as "unavailable".
    let reply_to: Option<i64> = row.try_get("reply_to").map_err(AppError::Internal)?;
    let reply = match reply_to {
        Some(id) => Some(ReplyReference {
            id,
            author_name: row
                .try_get::<Option<String>, _>("parent_author_name")
                .map_err(AppError::Internal)?,
            excerpt: row
                .try_get::<Option<String>, _>("parent_content")
                .map_err(AppError::Internal)?
                .map(|content| excerpt(&content)),
        }),
        None => None,
    };
    // The source of a copied announcement, when this message is a copy made by
    // following an announcement channel. The four columns are NULL on ordinary
    // messages, so `forwarded_from` is `None` there.
    let forwarded_from = match (
        row.try_get::<Option<String>, _>("forwarded_server_id")
            .ok()
            .flatten(),
        row.try_get::<Option<String>, _>("forwarded_channel_id")
            .ok()
            .flatten(),
    ) {
        (Some(server_id), Some(channel_id)) => Some(carbonis_protocol::ForwardedSource {
            server_id: Uuid::parse_str(&server_id)
                .map_err(|_| AppError::Internal(sqlx::Error::Protocol("bad uuid".into())))?,
            server_name: row
                .try_get("forwarded_server_name")
                .map_err(AppError::Internal)?,
            channel_id: Uuid::parse_str(&channel_id)
                .map_err(|_| AppError::Internal(sqlx::Error::Protocol("bad uuid".into())))?,
            channel_name: row
                .try_get("forwarded_channel_name")
                .map_err(AppError::Internal)?,
        }),
        _ => None,
    };
    Ok(Message {
        id: row.try_get("id").map_err(AppError::Internal)?,
        channel_id: uuid_of(row, "channel_id")?,
        author_id: uuid_of(row, "author_id")?,
        author_name: row.try_get("author_name").map_err(AppError::Internal)?,
        content: row.try_get("content").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        reply_to: reply,
        reactions: Vec::new(),
        via_webhook: row.try_get("via_webhook").map_err(AppError::Internal)?,
        forwarded_from,
        // Attachments are loaded separately and attached in place by
        // `attach_attachments`; a bare row starts with none.
        attachments: Vec::new(),
    })
}

fn row_to_member(row: &sqlx::sqlite::SqliteRow, role_ids: Vec<Uuid>) -> Result<Member> {
    let user_id = uuid_of(row, "user_id")?;
    let avatar: Option<String> = row
        .try_get("avatar_stored_name")
        .map_err(AppError::Internal)?;
    Ok(Member {
        user_id,
        username: row.try_get("username").map_err(AppError::Internal)?,
        joined_at: row.try_get("joined_at").map_err(AppError::Internal)?,
        role_ids,
        is_bot: row.try_get("is_bot").map_err(AppError::Internal)?,
        // The `timeout_until` column is only present when the member query
        // LEFT JOINs `member_timeouts`; default to `None` otherwise.
        timeout_until: row
            .try_get::<Option<i64>, _>("timeout_until")
            .unwrap_or(None),
        avatar_url: crate::avatars::avatar_url(user_id, avatar.as_deref()),
    })
}

/// All members of a server with their assigned roles, ordered by join time.
///
/// A member's active timeout (if any) is attached as `timeout_until`, so the
/// client can show until when a timed-out member is muted.
async fn members_with_roles(state: &AppState, server_id: Uuid) -> Result<Vec<Member>> {
    let now = now_ms();
    let member_rows = sqlx::query(
        "SELECT m.user_id, m.joined_at, u.username, u.is_bot, u.avatar_stored_name,
                mt.expires_at AS timeout_until
         FROM server_members m
         JOIN users u ON u.id = m.user_id
         LEFT JOIN member_timeouts mt
           ON mt.server_id = m.server_id AND mt.user_id = m.user_id AND mt.expires_at > ?
         WHERE m.server_id = ?
         ORDER BY m.joined_at",
    )
    .bind(now)
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;

    let role_rows = sqlx::query("SELECT user_id, role_id FROM member_roles WHERE server_id = ?")
        .bind(server_id.to_string())
        .fetch_all(&state.db)
        .await?;
    let mut roles_by_user: std::collections::HashMap<Uuid, Vec<Uuid>> = Default::default();
    for row in &role_rows {
        if let (Ok(user_id), Ok(role_id)) = (
            row.try_get::<String, _>("user_id"),
            row.try_get::<String, _>("role_id"),
        ) {
            if let (Ok(user_id), Ok(role_id)) =
                (Uuid::parse_str(&user_id), Uuid::parse_str(&role_id))
            {
                roles_by_user.entry(user_id).or_default().push(role_id);
            }
        }
    }

    let mut members = Vec::with_capacity(member_rows.len());
    for row in &member_rows {
        let user_id = uuid_of(row, "user_id")?;
        let role_ids = roles_by_user.remove(&user_id).unwrap_or_default();
        members.push(row_to_member(row, role_ids)?);
    }
    Ok(members)
}

/// All roles of a server, ordered by position then name.
async fn roles_of(state: &AppState, server_id: Uuid) -> Result<Vec<Role>> {
    let rows = sqlx::query(
        "SELECT id, server_id, name, position, permissions, managed, created_at
         FROM roles WHERE server_id = ? ORDER BY position, name",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    Ok(rows.iter().map(permissions::role_from_row).collect())
}

fn valid_email(email: &str) -> bool {
    let email = email.trim();
    email.len() <= 254 && email.contains('@') && !email.contains("..")
}

fn default_username(email: &str) -> String {
    let base: String = email
        .trim()
        .to_lowercase()
        .chars()
        .take_while(|c| *c != '@')
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == '.')
        .collect();
    let base = base.trim_matches(|c| c == '.' || c == '-' || c == '_');
    if base.len() < 2 {
        "player".to_string()
    } else {
        base.chars().take(32).collect()
    }
}

pub(crate) fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_SERVER_NAME {
        return None;
    }
    Some(name.to_string())
}

// ---------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------

async fn register(
    State(state): State<AppState>,
    Json(body): Json<RegisterRequest>,
) -> Result<(StatusCode, Json<AuthResponse>)> {
    if !valid_email(&body.email) {
        return Err(AppError::BadRequest("invalid email".into()));
    }
    if body.password.len() < 8 || body.password.len() > 256 {
        return Err(AppError::BadRequest(
            "password must be 8-256 characters".into(),
        ));
    }
    let email = body.email.trim().to_lowercase();
    let username = body
        .username
        .as_deref()
        .map(clean_name)
        .unwrap_or_else(|| Some(default_username(&email)))
        .ok_or_else(|| AppError::BadRequest("invalid username".into()))?;

    let existing: Option<i64> = sqlx::query("SELECT 1 FROM users WHERE email = ?")
        .bind(&email)
        .fetch_optional(&state.db)
        .await?
        .map(|_| 1);
    if existing.is_some() {
        return Err(AppError::Conflict("email already registered".into()));
    }

    let hash = auth::hash_password(&body.password)?;
    let id = Uuid::new_v4();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO users (id, email, username, password_hash, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(&email)
    .bind(&username)
    .bind(&hash)
    .bind(now)
    .execute(&state.db)
    .await?;

    let token = auth::create_session(&state, id).await?;
    Ok((
        StatusCode::CREATED,
        Json(AuthResponse {
            token,
            user: User {
                id,
                email,
                username,
                created_at: now,
                // A new account has no picture yet (ticket #69).
                avatar_url: None,
            },
        }),
    ))
}

async fn login(
    State(state): State<AppState>,
    Json(body): Json<LoginRequest>,
) -> Result<Json<AuthResponse>> {
    let email = body.email.trim().to_lowercase();
    let row = sqlx::query(
        "SELECT id, email, username, password_hash, created_at, avatar_stored_name FROM users WHERE email = ?",
    )
    .bind(&email)
    .fetch_optional(&state.db)
    .await?;
    let row = row.ok_or(AppError::Unauthenticated)?;
    let hash: String = row.try_get("password_hash").map_err(AppError::Internal)?;
    if !auth::verify_password(&body.password, &hash) {
        return Err(AppError::Unauthenticated);
    }
    let user = row_to_user(&row)?;
    let token = auth::create_session(&state, user.id).await?;
    Ok(Json(AuthResponse { token, user }))
}

async fn logout(State(state): State<AppState>, user: AuthUser) -> StatusCode {
    let _ = auth::delete_session(&state, &user.token).await;
    StatusCode::NO_CONTENT
}

async fn me(State(state): State<AppState>, user: AuthUser) -> Result<Json<User>> {
    let row = sqlx::query(
        "SELECT id, email, username, created_at, avatar_stored_name FROM users WHERE id = ?",
    )
    .bind(user.id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(row_to_user(&row)?))
}

// ---------------------------------------------------------------------------
// servers
// ---------------------------------------------------------------------------

async fn create_server(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateServerRequest>,
) -> Result<(StatusCode, Json<Server>)> {
    let name = clean_name(&body.name).ok_or_else(|| AppError::BadRequest("invalid name".into()))?;
    let id = Uuid::new_v4();
    let now = now_ms();
    let mut tx = state.db.begin().await?;
    sqlx::query("INSERT INTO servers (id, name, owner_id, created_at) VALUES (?, ?, ?, ?)")
        .bind(id.to_string())
        .bind(&name)
        .bind(user.id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)")
        .bind(id.to_string())
        .bind(user.id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await?;
    // Every server starts with a #general text channel.
    let channel_id = Uuid::new_v4();
    sqlx::query("INSERT INTO channels (id, server_id, name, kind, position, created_at) VALUES (?, ?, ?, 'text', 0, ?)")
        .bind(channel_id.to_string())
        .bind(id.to_string())
        .bind("general")
        .bind(now)
        .execute(&mut *tx)
        .await?;
    // Every server starts with the `@everyone` role: it applies to all
    // members, carries the default permissions and can never be deleted.
    sqlx::query(
        "INSERT INTO roles (id, server_id, name, position, permissions, managed, created_at)
         VALUES (?, ?, '@everyone', 0, ?, 1, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(id.to_string())
    .bind(Permissions::DEFAULT.bits() as i64)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let server = Server {
        id,
        name,
        owner_id: user.id,
        created_at: now,
        verification_level: carbonis_protocol::VerificationLevel::None,
        verification_duration_secs: 0,
        icon_url: None,
    };
    state
        .hub
        .send_to_user(
            user.id,
            carbonis_protocol::ServerEvent::ServerCreated {
                server: server.clone(),
            },
        )
        .await;
    Ok((StatusCode::CREATED, Json(server)))
}

/// `PATCH /api/servers/{id}`: rename the server. Needs Manage Server, and
/// every member sees the new name at once.
async fn update_server(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
    Json(body): Json<UpdateServerRequest>,
) -> Result<Json<Server>> {
    let server_id = parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ManageServer, server_id, None).await?;
    let name = clean_name(&body.name).ok_or_else(|| {
        AppError::BadRequest(format!(
            "the server name must not be empty or longer than {MAX_SERVER_NAME} bytes"
        ))
    })?;
    sqlx::query("UPDATE servers SET name = ? WHERE id = ?")
        .bind(&name)
        .bind(server_id.to_string())
        .execute(&state.db)
        .await?;
    let server = crate::verification::announce_server(&state, server_id).await?;
    Ok(Json(server))
}

async fn list_servers(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Server>>> {
    let rows = sqlx::query(
        "SELECT s.id, s.name, s.owner_id, s.created_at, s.verification_level, s.verification_duration_secs, s.icon_stored_name
         FROM servers s
         JOIN server_members m ON m.server_id = s.id
         WHERE m.user_id = ?
         ORDER BY s.created_at",
    )
    .bind(user.id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut servers = Vec::with_capacity(rows.len());
    for row in &rows {
        servers.push(row_to_server(row)?);
    }
    Ok(Json(servers))
}

async fn server_detail(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<ServerDetail>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let row = sqlx::query(
        "SELECT id, name, owner_id, created_at, verification_level, verification_duration_secs, icon_stored_name
         FROM servers WHERE id = ?",
    )
    .bind(server_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let server = row_to_server(&row)?;

    let channel_rows = sqlx::query(
        "SELECT id, server_id, name, kind, position, created_at FROM channels WHERE server_id = ? ORDER BY position, name",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut channels = Vec::with_capacity(channel_rows.len());
    for row in &channel_rows {
        channels.push(row_to_channel(row)?);
    }

    // Hide the channels the member is denied View Channel on (ticket #44).
    // The owner sees every channel; `visible_channels` returns them all.
    // Per-role overrides can hide a channel (or reveal one) on top of the
    // server-wide permissions, so a channel unlocked by a role granted
    // through onboarding appears right away (ticket #32).
    let ctx = permissions::role_context(&state, user.id, server_id).await?;
    let channels = match ctx {
        Some(ctx) => permissions::visible_channels(&state, &ctx, server_id, channels).await?,
        None => Vec::new(),
    };

    let members = members_with_roles(&state, server_id).await?;
    let roles = roles_of(&state, server_id).await?;

    Ok(Json(ServerDetail {
        server,
        channels,
        members,
        roles,
    }))
}

async fn create_channel(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<CreateChannelRequest>,
) -> Result<(StatusCode, Json<Channel>)> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::CreateChannel, server_id, None).await?;
    let name = clean_name(&body.name)
        .ok_or_else(|| AppError::BadRequest("invalid name".into()))?
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>();
    if name.is_empty() {
        return Err(AppError::BadRequest("invalid name".into()));
    }
    let kind = body.kind.unwrap_or(ChannelKind::Text);

    let position: i64 =
        sqlx::query("SELECT COALESCE(MAX(position) + 1, 0) AS p FROM channels WHERE server_id = ?")
            .bind(server_id.to_string())
            .fetch_one(&state.db)
            .await?
            .try_get("p")
            .map_err(AppError::Internal)?;

    let channel = Channel {
        id: Uuid::new_v4(),
        server_id,
        name,
        kind,
        position,
        created_at: now_ms(),
    };
    sqlx::query("INSERT INTO channels (id, server_id, name, kind, position, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(channel.id.to_string())
        .bind(server_id.to_string())
        .bind(&channel.name)
        .bind(match kind {
            ChannelKind::Text => "text",
            ChannelKind::Voice => "voice",
            ChannelKind::Announcement => "announcement",
            ChannelKind::Forum => "forum",
            ChannelKind::Stage => "stage",
        })
        .bind(channel.position)
        .bind(channel.created_at)
        .execute(&state.db)
        .await?;

    permissions::send_to_channel(
        &state,
        server_id,
        channel.id,
        carbonis_protocol::ServerEvent::ChannelCreated {
            server_id,
            channel: channel.clone(),
        },
    )
    .await;
    Ok((StatusCode::CREATED, Json(channel)))
}

// ---------------------------------------------------------------------------
// voice
// ---------------------------------------------------------------------------

/// Issue a voice access token for a voice channel.
///
/// Join permission is checked here, on the server, before a token is handed
/// out (NFR-2): a member without Connect cannot join, even by requesting a
/// token directly. The token's publish grant follows the member's Speak
/// permission, so a listen-only member cannot send audio either.
async fn voice_token(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<Json<VoiceTokenResponse>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let access = voice_access(&state, user.id, server_id, channel_id).await?;

    // Cloudflare Realtime (tickets #10, #30): the join records that the
    // member passed the checks; each published or subscribed track then gets
    // its own Cloudflare session through the /voice/cloudflare routes, which
    // check the permission for that track's source. Only the TURN credentials
    // go to the client, with the same publish verdicts LiveKit's token has.
    if let Some(cf) = state.cloudflare.clone() {
        // A wrong app secret is reported at join (ticket #10), so the join
        // makes one session to check it. The session is not used: Cloudflare
        // expires it, and every track gets its own session when published.
        let _credential_check = cf.api.create_session().await?;
        let ice_servers = cf.api.turn_credentials().await?;
        cf.join(channel_id, user.id);
        return Ok(Json(VoiceTokenResponse {
            url: String::new(),
            token: String::new(),
            can_publish: access.can_publish,
            can_publish_video: access.can_publish_video,
            can_stream: access.can_stream,
            backend: crate::voice::VoiceBackendKind::Cloudflare.as_str().into(),
            ice_servers,
        }));
    }

    let token = state.voice.access_token(&ParticipantGrant {
        identity: user.id.to_string(),
        display_name: user.username.clone(),
        room: channel_id.to_string(),
        can_publish: access.can_publish,
        can_publish_video: access.can_publish_video,
        can_stream: access.can_stream,
    });
    Ok(Json(VoiceTokenResponse {
        url: state.voice.url().to_string(),
        token,
        can_publish: access.can_publish,
        can_publish_video: access.can_publish_video,
        can_stream: access.can_stream,
        backend: crate::voice::VoiceBackendKind::LiveKit.as_str().into(),
        ice_servers: Vec::new(),
    }))
}

/// GET /api/servers/{id}/voice-members
///
/// Who is connected to each voice and stage channel, for the channel list.
/// Only channels the caller may see are included; empty ones are left out.
async fn voice_members(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<VoiceChannelMembers>>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let rows = sqlx::query(
        "SELECT id, server_id, name, kind, position, created_at FROM channels
         WHERE server_id = ? AND kind IN ('voice', 'stage') ORDER BY position, name",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let channels = rows
        .iter()
        .map(row_to_channel)
        .collect::<Result<Vec<_>>>()?;
    let channels = match permissions::role_context(&state, user.id, server_id).await? {
        Some(ctx) => permissions::visible_channels(&state, &ctx, server_id, channels).await?,
        None => Vec::new(),
    };
    let channel_ids: Vec<Uuid> = channels.iter().map(|c| c.id).collect();

    let mut participants = if let Some(cf) = &state.cloudflare {
        // A client that crashed never said it left; without an open socket
        // the member is not in the call.
        let mut online = Vec::new();
        for p in cf.participants(&channel_ids) {
            if let Ok(id) = Uuid::parse_str(&p.identity) {
                if state.hub.is_connected(id).await {
                    online.push(p);
                }
            }
        }
        online
    } else {
        let rooms: Vec<String> = channel_ids.iter().map(Uuid::to_string).collect();
        state
            .voice
            .participants(&rooms)
            .await
            .map_err(AppError::MediaFailed)?
    };
    if participants.is_empty() {
        return Ok(Json(Vec::new()));
    }

    let names: HashMap<String, String> = sqlx::query(
        "SELECT u.id, u.username FROM server_members m JOIN users u ON u.id = m.user_id
         WHERE m.server_id = ?",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?
    .iter()
    .filter_map(|r| Some((r.try_get("id").ok()?, r.try_get("username").ok()?)))
    .collect();

    // A stable order, so the list does not jump between refreshes.
    participants.sort_by_key(|p| names.get(&p.identity).map(|n| n.to_lowercase()));
    let out = channel_ids
        .into_iter()
        .map(|channel_id| {
            let room = channel_id.to_string();
            let members = participants
                .iter()
                .filter(|p| p.room == room)
                .filter_map(|p| {
                    Some(VoiceMember {
                        user_id: Uuid::parse_str(&p.identity).ok()?,
                        username: names.get(&p.identity)?.clone(),
                        muted: p.muted,
                        camera: p.camera,
                        streaming: p.streaming,
                    })
                })
                .collect();
            VoiceChannelMembers {
                channel_id,
                members,
            }
        })
        .filter(|c: &VoiceChannelMembers| !c.members.is_empty())
        .collect();
    Ok(Json(out))
}

/// The checks every voice join passes, whichever backend is configured (NFR-2):
/// the caller must hold Connect on the channel, must not be timed out, and the
/// channel must be a voice or stage channel. Returns whether the caller may
/// publish audio in it.
pub(crate) async fn voice_access(
    state: &AppState,
    user_id: Uuid,
    server_id: Uuid,
    channel_id: Uuid,
) -> Result<VoiceAccess> {
    permissions::check(state, user_id, Action::Connect, server_id, Some(channel_id)).await?;
    // A timed-out member cannot speak (ticket #7).
    permissions::require_not_timed_out(state, user_id, server_id).await?;

    // The channel must exist in this server and be a voice or stage channel.
    let row = sqlx::query("SELECT kind FROM channels WHERE id = ? AND server_id = ?")
        .bind(channel_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let kind: String = row.try_get("kind").map_err(AppError::Internal)?;
    if kind != "voice" && kind != "stage" {
        return Err(AppError::BadRequest(
            "channel is not a voice or stage channel".into(),
        ));
    }

    // Publish only when the member may speak in this channel; everyone else
    // gets a listen-only token.
    let can_publish =
        permissions::check(state, user_id, Action::Speak, server_id, Some(channel_id))
            .await
            .is_ok();

    // Stage channels (ticket #11): the server is the source of truth for who
    // may talk. Audience members get a listen-only token even when they hold
    // Speak, so the media server — not just the UI — stops them from
    // publishing audio. Only invited speakers publish.
    let can_publish = if kind == "stage" {
        crate::stage::is_speaker(state, channel_id, user_id).await?
    } else {
        can_publish
    };

    // Webcam video (ticket #9): publishing video needs the Video permission
    // on top of being allowed to publish at all. The token's
    // `canPublishSources` grant then lets the media server enforce it.
    let can_publish_video = can_publish
        && permissions::check(state, user_id, Action::Video, server_id, Some(channel_id))
            .await
            .is_ok();
    // Screen sharing (ticket #28) and game streaming (ticket #29): the Stream
    // permission decides, checked on this channel. In a stage channel only a
    // speaker may stream, the same rule that decides who publishes audio
    // there. The media server enforces it through the token.
    let can_stream =
        permissions::check(state, user_id, Action::Stream, server_id, Some(channel_id))
            .await
            .is_ok()
            && (kind != "stage" || can_publish);

    Ok(VoiceAccess {
        can_publish,
        can_publish_video,
        can_stream,
    })
}

/// What a member may do in a voice channel, decided on the server.
pub(crate) struct VoiceAccess {
    pub can_publish: bool,
    pub can_publish_video: bool,
    pub can_stream: bool,
}

// ---------------------------------------------------------------------------
// stage channels (ticket #11)
// ---------------------------------------------------------------------------

/// GET /api/servers/{id}/channels/{channel_id}/stage
///
/// The live state of a stage channel: speakers, raised hands and topic. Any
/// member who can view the channel may read it.
async fn get_stage_state(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<Json<StageState>> {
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
    crate::stage::require_stage_channel(&state, server_id, channel_id).await?;
    Ok(Json(crate::stage::load_state(&state, channel_id).await?))
}

/// PUT /api/servers/{id}/channels/{channel_id}/stage/hand
///
/// Raise or lower the caller's own hand. Audience members only.
async fn set_stage_hand(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let raised = body
        .get("raised")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| AppError::BadRequest("missing 'raised'".into()))?;
    crate::stage::set_hand(&state, server_id, channel_id, user.id, raised).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// PUT /api/servers/{id}/channels/{channel_id}/stage/speakers
///
/// Invite a member on stage or move them back to the audience. Requires the
/// Manage Stage permission; the server refuses everyone else (NFR-2).
async fn set_stage_speaker(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<StageSpeakerRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    crate::stage::set_speaker(
        &state,
        server_id,
        channel_id,
        user.id,
        body.user_id,
        body.speak,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/servers/{id}/channels/{channel_id}/stage/start
///
/// Start the stage with a topic. Requires the Manage Stage permission.
async fn start_stage(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<StageStartRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    crate::stage::start(&state, server_id, channel_id, user.id, &body.topic).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/servers/{id}/channels/{channel_id}/stage/end
///
/// End the stage. Requires the Manage Stage permission.
async fn end_stage(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    crate::stage::end(&state, server_id, channel_id, user.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// messages
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub struct MessagesQuery {
    /// Return messages with id strictly less than this (for pagination).
    pub before: Option<i64>,
    /// Return messages with id strictly greater than this, oldest first
    /// (for catching up after a drop). Mutually exclusive with `before`.
    pub since: Option<i64>,
    /// Centre the window on this message id (for jumping to a search result).
    /// Mutually exclusive with `before` and `since`.
    pub around: Option<i64>,
    pub limit: Option<i64>,
}

/// The columns every message query selects, plus the parent quote for replies.
///
/// The two `LEFT JOIN`s fetch the replied-to message and its author. They are
/// left joins so a reply whose parent was deleted still comes back (with the
/// joined columns NULL), letting the client render "original message
/// unavailable" instead of losing the reply.
pub(crate) const MESSAGE_SELECT: &str =
    "SELECT m.id, m.channel_id, m.author_id, m.content, m.created_at,
               COALESCE(m.webhook_name, u.username) AS author_name,
               m.webhook_id IS NOT NULL AS via_webhook,
               m.reply_to AS reply_to,
               pu.username AS parent_author_name,
               pc.content AS parent_content,
               m.forwarded_server_id, m.forwarded_server_name,
               m.forwarded_channel_id, m.forwarded_channel_name
        FROM messages m
        JOIN users u ON u.id = m.author_id
        LEFT JOIN messages pc ON pc.id = m.reply_to
        LEFT JOIN users pu ON pu.id = pc.author_id";

async fn list_messages(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Query(query): Query<MessagesQuery>,
) -> Result<Json<MessagesResponse>> {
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

    let limit = query.limit.unwrap_or(50).clamp(1, 100);

    // Catch-up mode: everything newer than `since`, oldest first.
    if let Some(since) = query.since {
        let rows = sqlx::query(&format!(
            "{MESSAGE_SELECT}
             WHERE m.channel_id = ? AND m.post_id IS NULL AND m.thread_id IS NULL AND m.id > ?
             ORDER BY m.id ASC LIMIT ?",
        ))
        .bind(channel_id.to_string())
        .bind(since)
        .bind(limit)
        .fetch_all(&state.db)
        .await?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in &rows {
            messages.push(row_to_message(row)?);
        }
        attach_reactions(&state, &mut messages).await?;
        attach_attachments(&state, &mut messages).await?;
        return Ok(Json(MessagesResponse {
            messages,
            has_more: false,
        }));
    }

    // Jump mode: a window of messages centred on `around`, oldest first, so a
    // search result can be opened in context even when it is far older than
    // the latest page. `has_more` reports whether older messages exist before
    // the window, which drives the "Load older messages" button.
    if let Some(around) = query.around {
        let limit = query.limit.unwrap_or(50).clamp(1, 100);
        let half = limit / 2;
        // The target and everything before it, newest first, then reversed.
        let before_rows = sqlx::query(&format!(
            "{MESSAGE_SELECT}
             WHERE m.channel_id = ? AND m.post_id IS NULL AND m.thread_id IS NULL AND m.id <= ?
             ORDER BY m.id DESC LIMIT ?",
        ))
        .bind(channel_id.to_string())
        .bind(around)
        .bind(half + 1)
        .fetch_all(&state.db)
        .await?;
        let has_more = before_rows.len() as i64 > half;
        let mut messages: Vec<Message> = before_rows
            .iter()
            .take(half as usize)
            .map(row_to_message)
            .collect::<Result<_>>()?;
        messages.reverse(); // oldest first
                            // Everything after the target, oldest first.
        let after_rows = sqlx::query(&format!(
            "{MESSAGE_SELECT}
             WHERE m.channel_id = ? AND m.post_id IS NULL AND m.thread_id IS NULL AND m.id > ?
             ORDER BY m.id ASC LIMIT ?",
        ))
        .bind(channel_id.to_string())
        .bind(around)
        .bind(limit - half)
        .fetch_all(&state.db)
        .await?;
        let after: Vec<Message> = after_rows
            .iter()
            .map(row_to_message)
            .collect::<Result<_>>()?;
        messages.extend(after);
        attach_reactions(&state, &mut messages).await?;
        attach_attachments(&state, &mut messages).await?;
        return Ok(Json(MessagesResponse { messages, has_more }));
    }

    let rows = if let Some(before) = query.before {
        sqlx::query(&format!(
            "{MESSAGE_SELECT}
             WHERE m.channel_id = ? AND m.post_id IS NULL AND m.thread_id IS NULL AND m.id < ?
             ORDER BY m.id DESC LIMIT ?",
        ))
        .bind(channel_id.to_string())
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query(&format!(
            "{MESSAGE_SELECT}
             WHERE m.channel_id = ? AND m.post_id IS NULL AND m.thread_id IS NULL
             ORDER BY m.id DESC LIMIT ?",
        ))
        .bind(channel_id.to_string())
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    };

    let has_more = rows.len() as i64 > limit;
    let mut messages: Vec<Message> = rows
        .iter()
        .take(limit as usize)
        .map(row_to_message)
        .collect::<Result<_>>()?;
    messages.reverse(); // oldest first
    attach_reactions(&state, &mut messages).await?;
    attach_attachments(&state, &mut messages).await?;
    Ok(Json(MessagesResponse { messages, has_more }))
}

pub(crate) const MAX_MESSAGE_LEN: usize = 2000;

pub(crate) async fn send_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<Message>)> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    // An announcement channel only accepts posts from roles holding the Post
    // Announcements permission; an ordinary channel accepts Post Message. The
    // kind is read here so the right permission is checked; a channel that
    // does not exist falls through to the ordinary check, which refuses it.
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
    // A forum channel only takes titled posts (see `crate::forum`).
    if channel_kind.as_deref() == Some("forum") {
        return Err(AppError::BadRequest(
            "this is a forum channel: create a post instead".into(),
        ));
    }
    // A timed-out member can read but cannot post (ticket #7).
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    // A member who does not meet the server's verification level cannot post
    // (ticket #31). Enforced here so a direct API call cannot bypass it.
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    // A message is text, files, or both: the text may be empty when files are
    // attached, but a message with neither is refused.
    let content = body.content.trim();
    if content.len() > MAX_MESSAGE_LEN || (content.is_empty() && body.attachment_ids.is_empty()) {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            MAX_MESSAGE_LEN
        )));
    }

    // AutoMod filters (ticket #13): a matching message is blocked before it is
    // stored or delivered, and the author is told why.
    crate::automod::check_message(&state, server_id, user.id, content).await?;

    // A reply must quote a message that exists in this same channel. Fetch the
    // parent's author and content in the same query so the quote can be built
    // without a second round-trip.
    let reply = match body.reply_to {
        Some(parent_id) => {
            let parent = sqlx::query(
                "SELECT u.username AS author_name, m.content
                 FROM messages m JOIN users u ON u.id = m.author_id
                 WHERE m.id = ? AND m.channel_id = ?",
            )
            .bind(parent_id)
            .bind(channel_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .ok_or(AppError::NotFound)?;
            Some(ReplyReference {
                id: parent_id,
                author_name: Some(parent.try_get("author_name").map_err(AppError::Internal)?),
                excerpt: Some(excerpt(
                    &parent
                        .try_get::<String, _>("content")
                        .map_err(AppError::Internal)?,
                )),
            })
        }
        None => None,
    };

    let now = now_ms();
    // The message insert and the attachment linking share one transaction: if
    // any attachment id is invalid (missing, from another channel, already
    // attached, or uploaded by someone else) the whole send is rolled back, so
    // a rejected send never leaves a message in history or half-linked files.
    // The transaction is dropped without commit on error, which rolls back.
    let mut tx = state.db.begin().await?;
    let result = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, reply_to, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(content)
    .bind(body.reply_to)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let message_id = result.last_insert_rowid();

    // Link any files the client uploaded for this message. Each id must be an
    // unattached upload in this channel made by the sender; the linked files
    // ride along on the message so they appear live for everyone who can see
    // it.
    let attachments = crate::uploads::link_attachments(
        &mut tx,
        channel_id,
        message_id,
        user.id,
        &body.attachment_ids,
    )
    .await?;
    tx.commit().await?;

    let message = Message {
        id: message_id,
        channel_id,
        author_id: user.id,
        author_name: user.username.clone(),
        content: content.to_string(),
        created_at: now,
        reply_to: reply,
        reactions: Vec::new(),
        via_webhook: false,
        forwarded_from: None,
        attachments,
    };

    // Live fan-out to the members who may view the channel.
    permissions::send_to_channel(
        &state,
        server_id,
        channel_id,
        carbonis_protocol::ServerEvent::MessageCreated {
            server_id,
            channel_id,
            message: message.clone(),
        },
    )
    .await;
    // Also push the attachment list explicitly, so connected members see the
    // files even if they join the message list mid-flight.
    if !message.attachments.is_empty() {
        permissions::send_to_channel(
            &state,
            server_id,
            channel_id,
            carbonis_protocol::ServerEvent::MessageAttachmentsUpdated {
                server_id,
                channel_id,
                message_id,
                attachments: message.attachments.clone(),
            },
        )
        .await;
    }

    // An announcement posted into an announcement channel is copied into every
    // channel that follows it, marked with the source it came from.
    if channel_kind.as_deref() == Some("announcement") {
        crate::announcements::copy_to_follows(&state, channel_id, &message).await?;
    }

    Ok((StatusCode::CREATED, Json(message)))
}

// ---------------------------------------------------------------------------
// reactions
// ---------------------------------------------------------------------------

/// A reaction emoji must be a short, non-empty run of printable Unicode.
fn valid_emoji(emoji: &str) -> bool {
    !emoji.is_empty() && emoji.chars().count() <= 8 && emoji.chars().all(|c| !c.is_control())
}

/// Load the reactions for the given messages and attach them in place.
pub(crate) async fn attach_reactions(state: &AppState, messages: &mut [Message]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = messages.iter().map(|m| m.id).collect();
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT message_id, emoji, user_id FROM message_reactions
         WHERE message_id IN ({placeholders}) ORDER BY created_at, rowid"
    );
    let mut q = sqlx::query(&sql);
    for id in &ids {
        q = q.bind(id);
    }
    let rows = q.fetch_all(&state.db).await?;
    let mut map: HashMap<i64, Vec<Reaction>> = HashMap::new();
    for row in &rows {
        let message_id: i64 = row.try_get("message_id").map_err(AppError::Internal)?;
        let emoji: String = row.try_get("emoji").map_err(AppError::Internal)?;
        let user_id: String = row.try_get("user_id").map_err(AppError::Internal)?;
        let entry = map.entry(message_id).or_default();
        if let Some(react) = entry.iter_mut().find(|react| react.emoji == emoji) {
            react.count += 1;
            if let Ok(uid) = Uuid::parse_str(&user_id) {
                react.user_ids.push(uid);
            }
        } else {
            entry.push(Reaction {
                emoji,
                count: 1,
                user_ids: Uuid::parse_str(&user_id).into_iter().collect(),
            });
        }
    }
    for m in messages.iter_mut() {
        if let Some(reacts) = map.remove(&m.id) {
            m.reactions = reacts;
        }
    }
    Ok(())
}

/// Load the file attachments for the given messages and attach them in place,
/// mirroring [`attach_reactions`]. Messages without files keep an empty list.
pub(crate) async fn attach_attachments(state: &AppState, messages: &mut [Message]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = messages.iter().map(|m| m.id).collect();
    let map = crate::uploads::attachments_for_messages(state, &ids).await?;
    for m in messages.iter_mut() {
        if let Some(attachments) = map.get(&m.id) {
            m.attachments = attachments.clone();
        }
    }
    Ok(())
}

async fn add_reaction(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id, message_id, emoji)): Path<(String, String, i64, String)>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    // Anyone who can view the channel may react to its messages.
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    // A timed-out member cannot react (ticket #7).
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    if !valid_emoji(&emoji) {
        return Err(AppError::BadRequest("invalid emoji".into()));
    }
    // The message must exist in this channel.
    let exists: Option<i64> =
        sqlx::query("SELECT id FROM messages WHERE id = ? AND channel_id = ?")
            .bind(message_id)
            .bind(channel_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
    if exists.is_none() {
        return Err(AppError::NotFound);
    }
    // A user cannot add the same emoji twice to one message.
    let already = sqlx::query(
        "SELECT 1 FROM message_reactions WHERE message_id = ? AND user_id = ? AND emoji = ?",
    )
    .bind(message_id)
    .bind(user.id.to_string())
    .bind(&emoji)
    .fetch_optional(&state.db)
    .await?;
    if already.is_some() {
        return Err(AppError::Conflict("already reacted with this emoji".into()));
    }
    sqlx::query(
        "INSERT INTO message_reactions (message_id, user_id, emoji, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(message_id)
    .bind(user.id.to_string())
    .bind(&emoji)
    .bind(now_ms())
    .execute(&state.db)
    .await?;
    broadcast_reactions(&state, server_id, channel_id, message_id).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_reaction(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id, message_id, emoji)): Path<(String, String, i64, String)>,
) -> Result<StatusCode> {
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
    // A timed-out member cannot react (ticket #7).
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    if !valid_emoji(&emoji) {
        return Err(AppError::BadRequest("invalid emoji".into()));
    }
    let deleted = sqlx::query(
        "DELETE FROM message_reactions WHERE message_id = ? AND user_id = ? AND emoji = ?",
    )
    .bind(message_id)
    .bind(user.id.to_string())
    .bind(&emoji)
    .execute(&state.db)
    .await?
    .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound);
    }
    broadcast_reactions(&state, server_id, channel_id, message_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Recompute one message's reactions and push them to every member.
async fn broadcast_reactions(state: &AppState, server_id: Uuid, channel_id: Uuid, message_id: i64) {
    let rows = sqlx::query(
        "SELECT emoji, user_id FROM message_reactions WHERE message_id = ? ORDER BY created_at, rowid",
    )
    .bind(message_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let mut reactions: Vec<Reaction> = Vec::new();
    for row in &rows {
        let emoji: String = row.try_get("emoji").unwrap_or_default();
        let user_id: String = row.try_get("user_id").unwrap_or_default();
        if let Some(react) = reactions.iter_mut().find(|react| react.emoji == emoji) {
            react.count += 1;
            if let Ok(uid) = Uuid::parse_str(&user_id) {
                react.user_ids.push(uid);
            }
        } else {
            reactions.push(Reaction {
                emoji,
                count: 1,
                user_ids: Uuid::parse_str(&user_id).into_iter().collect(),
            });
        }
    }
    permissions::send_to_channel(
        state,
        server_id,
        channel_id,
        carbonis_protocol::ServerEvent::MessageReactionsUpdated {
            server_id,
            channel_id,
            message_id,
            reactions,
        },
    )
    .await;
}

// ---------------------------------------------------------------------------
// invites
// ---------------------------------------------------------------------------

fn random_code() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 10)
}

async fn create_invite(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Invite>)> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::Invite, server_id, None).await?;

    // Retry on the (astronomically unlikely) code collision.
    let mut code = String::new();
    for _ in 0..5 {
        let candidate = random_code();
        let taken: Option<i64> = sqlx::query("SELECT 1 FROM invites WHERE code = ?")
            .bind(&candidate)
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
        if taken.is_none() {
            code = candidate;
            break;
        }
    }
    if code.is_empty() {
        return Err(AppError::Internal(sqlx::Error::Protocol(
            "could not allocate invite code".into(),
        )));
    }

    let now = now_ms();
    sqlx::query(
        "INSERT INTO invites (code, server_id, created_by, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&code)
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    let server_name: String = sqlx::query("SELECT name FROM servers WHERE id = ?")
        .bind(server_id.to_string())
        .fetch_one(&state.db)
        .await?
        .try_get("name")
        .map_err(AppError::Internal)?;

    Ok((
        StatusCode::CREATED,
        Json(Invite {
            code,
            server_id,
            server_name,
            created_at: now,
        }),
    ))
}

// ---------------------------------------------------------------------------
// roles
// ---------------------------------------------------------------------------

async fn list_roles(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<Role>>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;
    Ok(Json(roles_of(&state, server_id).await?))
}

async fn create_role(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<CreateRoleRequest>,
) -> Result<(StatusCode, Json<Role>)> {
    let server_id = parse_uuid(&id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;

    let name = clean_name(&body.name).ok_or_else(|| AppError::BadRequest("invalid name".into()))?;
    // Role names identify a role in the UI, so they are unique per server.
    ensure_name_free(&state, server_id, &name, None).await?;
    let permissions = body.permissions.unwrap_or_default();
    // A role manager may only grant permissions they hold themselves.
    permissions::check_grantable(&actor, permissions)?;

    let now = now_ms();
    // New roles go on top unless a position is given.
    let position = match body.position {
        Some(position) => position,
        None => {
            let top: Option<i64> =
                sqlx::query_scalar("SELECT MAX(position) FROM roles WHERE server_id = ?")
                    .bind(server_id.to_string())
                    .fetch_one(&state.db)
                    .await?;
            top.unwrap_or(0) + 1
        }
    };
    // A role manager may not create a role at or above their own highest role.
    // The default position is "top of the list", which is always above a role
    // manager, so say so rather than returning a bare 403.
    if !actor.is_owner && position >= actor.highest_position {
        return Err(AppError::Denied(format!(
            "a new role would sit at position {position}, at or above your own highest role; \
             ask the owner to create it, or give it a lower position"
        )));
    }

    let role_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO roles (id, server_id, name, position, permissions, managed, created_at)
         VALUES (?, ?, ?, ?, ?, 0, ?)",
    )
    .bind(role_id.to_string())
    .bind(server_id.to_string())
    .bind(&name)
    .bind(position)
    .bind(permissions.bits() as i64)
    .bind(now)
    .execute(&state.db)
    .await?;

    let role = Role {
        id: role_id,
        server_id,
        name,
        position,
        permissions,
        managed: false,
        created_at: now,
    };
    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::RoleCreated {
            server_id,
            role: role.clone(),
        },
    )
    .await;
    Ok((StatusCode::CREATED, Json(role)))
}

async fn update_role(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, role_id)): Path<(String, String)>,
    Json(body): Json<UpdateRoleRequest>,
) -> Result<Json<Role>> {
    let server_id = parse_uuid(&id)?;
    let role_id = parse_uuid(&role_id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;
    // The role must exist in this server and sit below the actor's highest
    // role: a role manager cannot edit a higher role.
    let current = permissions::require_can_manage_role(&state, &actor, server_id, role_id).await?;

    let name = match &body.name {
        Some(name) => {
            let name =
                clean_name(name).ok_or_else(|| AppError::BadRequest("invalid name".into()))?;
            ensure_name_free(&state, server_id, &name, Some(role_id)).await?;
            Some(name)
        }
        None => None,
    };
    let permissions = match body.permissions {
        Some(permissions) => {
            // A role manager may only grant permissions they hold themselves.
            permissions::check_grantable(&actor, permissions)?;
            Some(permissions)
        }
        None => None,
    };
    let position = match body.position {
        Some(position) => {
            // A role manager may not move a role to or above their own
            // highest role.
            if !actor.is_owner && position >= actor.highest_position {
                return Err(AppError::Denied(format!(
                    "\"{}\" would sit at position {position}, at or above your own highest role",
                    current.name
                )));
            }
            Some(position)
        }
        None => None,
    };
    if name.is_none() && permissions.is_none() && position.is_none() {
        return Ok(Json(current));
    }

    sqlx::query(
        "UPDATE roles SET
            name = COALESCE(?, name),
            position = COALESCE(?, position),
            permissions = COALESCE(?, permissions)
         WHERE id = ? AND server_id = ?",
    )
    .bind(name.as_deref())
    .bind(position)
    .bind(permissions.map(|p| p.bits() as i64))
    .bind(role_id.to_string())
    .bind(server_id.to_string())
    .execute(&state.db)
    .await?;

    let row = sqlx::query(
        "SELECT id, server_id, name, position, permissions, managed, created_at
         FROM roles WHERE id = ?",
    )
    .bind(role_id.to_string())
    .fetch_one(&state.db)
    .await?;
    let role = permissions::role_from_row(&row);
    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::RoleUpdated {
            server_id,
            role: role.clone(),
        },
    )
    .await;
    Ok(Json(role))
}

/// Move a role one step up or down the list, atomically.
///
/// The list is ordered the way clients show it: non-managed roles by position
/// (highest first) then name, and the managed `@everyone` role last. The
/// moved role swaps places with its neighbour, and the positions are then
/// renumbered from the first changed slot downwards so that every role sits
/// strictly above the one below it. That also resolves two roles sharing a
/// position. Only roles from that slot down change; the rest keep their
/// values. Returns the whole list in its new order.
async fn move_role(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, role_id)): Path<(String, String)>,
    Json(body): Json<MoveRoleRequest>,
) -> Result<Json<Vec<Role>>> {
    let server_id = parse_uuid(&id)?;
    let role_id = parse_uuid(&role_id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;
    let moved = permissions::require_can_manage_role(&state, &actor, server_id, role_id).await?;
    if moved.managed {
        return Err(AppError::BadRequest(
            "the @everyone role cannot be moved".into(),
        ));
    }

    let mut tx = state.db.begin().await?;
    let rows = sqlx::query(
        "SELECT id, server_id, name, position, permissions, managed, created_at
         FROM roles WHERE server_id = ?
         ORDER BY managed ASC, position DESC, name ASC",
    )
    .bind(server_id.to_string())
    .fetch_all(&mut *tx)
    .await?;
    let mut ordered: Vec<Role> = rows.iter().map(permissions::role_from_row).collect();

    let index = ordered
        .iter()
        .position(|r| r.id == role_id)
        .ok_or(AppError::NotFound)?;
    let neighbour = if body.up {
        index.checked_sub(1)
    } else {
        Some(index + 1)
    }
    .filter(|&n| n < ordered.len() && !ordered[n].managed)
    .ok_or_else(|| {
        AppError::BadRequest(format!(
            "\"{}\" is already at the {} of the list",
            moved.name,
            if body.up { "top" } else { "bottom" }
        ))
    })?;

    ordered.swap(index, neighbour);
    let start = index.min(neighbour);
    let mut prev = start.checked_sub(1).map(|i| ordered[i].position);
    let mut changed: Vec<Role> = Vec::new();
    for role in ordered[start..].iter_mut() {
        let old = role.position;
        let new = match prev {
            Some(above) if old >= above => above.checked_sub(1).ok_or_else(|| {
                AppError::BadRequest("there is no room left for this position".into())
            })?,
            _ => old,
        };
        if new != old {
            if !actor.is_owner && (old >= actor.highest_position || new >= actor.highest_position) {
                return Err(AppError::Denied(format!(
                    "you cannot move \"{}\": it would change \"{}\", which is not below your own highest role",
                    moved.name, role.name
                )));
            }
            role.position = new;
            changed.push(role.clone());
        }
        prev = Some(role.position);
    }

    for role in &changed {
        sqlx::query("UPDATE roles SET position = ? WHERE id = ? AND server_id = ?")
            .bind(role.position)
            .bind(role.id.to_string())
            .bind(server_id.to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    for role in changed {
        broadcast_role(
            &state,
            server_id,
            carbonis_protocol::ServerEvent::RoleUpdated { server_id, role },
        )
        .await;
    }
    Ok(Json(ordered))
}

async fn delete_role(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, role_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let role_id = parse_uuid(&role_id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;
    let role = permissions::require_can_manage_role(&state, &actor, server_id, role_id).await?;
    if role.managed {
        return Err(AppError::BadRequest(
            "the @everyone role cannot be deleted".into(),
        ));
    }

    // Assignments go with the role (ON DELETE CASCADE).
    sqlx::query("DELETE FROM roles WHERE id = ?")
        .bind(role_id.to_string())
        .execute(&state.db)
        .await?;

    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::RoleDeleted { server_id, role_id },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_member_roles(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, target_id)): Path<(String, String)>,
    Json(body): Json<SetMemberRolesRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let target_id = parse_uuid(&target_id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;

    // The target must be a member of the server.
    sqlx::query("SELECT 1 FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;

    // Every role must belong to this server, sit below the actor's highest
    // role, and carry only permissions the actor holds.
    let mut granted = Permissions::default();
    for &role_id in &body.role_ids {
        let role = permissions::require_can_manage_role(&state, &actor, server_id, role_id).await?;
        if role.managed {
            return Err(AppError::BadRequest(
                "@everyone applies to every member and cannot be assigned".into(),
            ));
        }
        permissions::check_grantable(&actor, role.permissions)?;
        granted = granted.union(role.permissions);
    }
    permissions::check_grantable(&actor, granted)?;

    sqlx::query("DELETE FROM member_roles WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .execute(&state.db)
        .await?;
    for &role_id in &body.role_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)",
        )
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .bind(role_id.to_string())
        .execute(&state.db)
        .await?;
    }

    // Everyone in the server learns the new assignment; the affected member's
    // own permissions change with it, without reconnecting.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberRolesUpdated {
                server_id,
                user_id: target_id,
                role_ids: body.role_ids.clone(),
            },
        )
        .await;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// channel role overrides
// ---------------------------------------------------------------------------

/// The per-channel permission overrides of one channel, as stored rows.
///
/// Allowed with Manage Roles or for the server owner, like the role endpoints.
async fn list_channel_overrides(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<ChannelOverride>>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    permissions::require_manage_roles(&state, user.id, server_id).await?;

    // The channel must belong to this server.
    let ok = sqlx::query("SELECT 1 FROM channels WHERE id = ? AND server_id = ?")
        .bind(channel_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    if ok.is_none() {
        return Err(AppError::NotFound);
    }

    let overrides = permissions::channel_overrides(&state, channel_id).await?;
    Ok(Json(overrides))
}

/// Replace the per-channel permission overrides of one channel.
///
/// The actor must hold Manage Roles or be the server owner (enforced by
/// [`permissions::require_manage_roles`]). As with role editing, each changed
/// role must belong to the server and sit below the actor's highest role, and
/// the actor may only allow a permission they hold themselves. Bits outside
/// [`carbonis_protocol::CHANNEL_PERMISSIONS`] are ignored: only channel-level
/// permissions can be overridden here.
async fn set_channel_overrides(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<SetChannelOverridesRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let actor = permissions::require_manage_roles(&state, user.id, server_id).await?;

    // The channel must belong to this server.
    let ok = sqlx::query("SELECT 1 FROM channels WHERE id = ? AND server_id = ?")
        .bind(channel_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    if ok.is_none() {
        return Err(AppError::NotFound);
    }

    // Validate every entry before writing anything: the request is the full
    // desired state, so a partial write would corrupt the channel's settings.
    // As with role editing, each changed role must belong to the server and
    // sit below the actor's highest role, and the actor may only allow or deny
    // permissions they hold themselves.
    for entry in &body.overrides {
        if entry.state == OverrideState::Inherit {
            continue;
        }
        // Bits outside the channel-level set are masked away; an entry that
        // is nothing but server-wide bits changes nothing and is skipped.
        let permission = entry.permission.channel_level();
        if permission.is_empty() {
            continue;
        }
        permissions::require_can_manage_role(&state, &actor, server_id, entry.role_id).await?;
        permissions::check_grantable(&actor, permission)?;
    }

    // Replace the stored rows: delete, then re-insert the non-inherit entries.
    sqlx::query("DELETE FROM channel_role_overrides WHERE channel_id = ?")
        .bind(channel_id.to_string())
        .execute(&state.db)
        .await?;
    let mut by_role: HashMap<Uuid, (Permissions, Permissions)> = HashMap::new();
    for entry in &body.overrides {
        if entry.state == OverrideState::Inherit {
            continue;
        }
        let permission = entry.permission.channel_level();
        if permission.is_empty() {
            continue;
        }
        let slot = by_role.entry(entry.role_id).or_default();
        match entry.state {
            OverrideState::Allow => slot.0 |= permission,
            OverrideState::Deny => slot.1 |= permission,
            OverrideState::Inherit => {}
        }
    }
    for (role_id, (allow, deny)) in by_role {
        sqlx::query(
            "INSERT INTO channel_role_overrides (channel_id, role_id, allow, deny) VALUES (?, ?, ?, ?)",
        )
        .bind(channel_id.to_string())
        .bind(role_id.to_string())
        .bind(allow.bits() as i64)
        .bind(deny.bits() as i64)
        .execute(&state.db)
        .await?;
    }

    // Everyone in the server learns the new overrides, so members' abilities
    // in the channel change without reconnecting.
    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::ChannelOverridesUpdated {
            server_id,
            channel_id,
            overrides: permissions::channel_overrides(&state, channel_id).await?,
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// moderation: timeouts
// ---------------------------------------------------------------------------

/// The longest a timeout may last: 28 days, in seconds.
const MAX_TIMEOUT_SECS: i64 = 28 * 24 * 60 * 60;

/// Time out a member for a chosen duration.
///
/// The actor must hold `TimeoutMembers` and outrank the target (enforced by
/// [`permissions::require_can_timeout`]). The timeout is stored with an
/// absolute expiry; the member can read but cannot post, react or speak until
/// it passes, and the row is simply ignored once it does.
async fn timeout_member(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, target_id)): Path<(String, String)>,
    Json(body): Json<TimeoutMemberRequest>,
) -> Result<Json<MemberTimeout>> {
    let server_id = parse_uuid(&id)?;
    let target_id = parse_uuid(&target_id)?;
    permissions::require_can_timeout(&state, user.id, server_id, target_id).await?;

    if body.duration_secs < 1 || body.duration_secs > MAX_TIMEOUT_SECS {
        return Err(AppError::BadRequest(format!(
            "duration must be between 1 second and {MAX_TIMEOUT_SECS} seconds"
        )));
    }

    let reason = audit::clean_reason(body.reason)?;

    // The target must be a member of the server.
    sqlx::query("SELECT 1 FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;

    let now = now_ms();
    let mut tx = state.db.begin().await?;
    let expires_at = now + body.duration_secs * 1000;
    sqlx::query(
        "INSERT INTO member_timeouts (server_id, user_id, expires_at, actor_id, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (server_id, user_id) DO UPDATE SET
           expires_at = excluded.expires_at,
           actor_id = excluded.actor_id,
           created_at = excluded.created_at",
    )
    .bind(server_id.to_string())
    .bind(target_id.to_string())
    .bind(expires_at)
    .bind(user.id.to_string())
    .bind(now)
    .execute(&mut *tx)
    .await?;
    audit::record(
        &mut tx,
        server_id,
        ModerationAction::Timeout,
        user.id,
        target_id,
        reason.as_deref(),
    )
    .await?;
    tx.commit().await?;

    // A member already in a voice channel stops being heard at once (ticket #51).
    crate::voice::silence_timed_out_member(&state, server_id, target_id).await;

    // Tell everyone the member is muted until `expires_at`.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberTimedOut {
                server_id,
                user_id: target_id,
                expires_at,
            },
        )
        .await;

    Ok(Json(MemberTimeout {
        user_id: target_id,
        expires_at,
    }))
}

/// Remove a member's timeout early.
///
/// The actor must hold `TimeoutMembers` and outrank the target. Removing a
/// timeout that is not active is a no-op that still returns success, so the
/// client does not need to track whether one is running.
async fn remove_timeout(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, target_id)): Path<(String, String)>,
    body: Option<Json<ModerationRequest>>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let target_id = parse_uuid(&target_id)?;
    permissions::require_can_timeout(&state, user.id, server_id, target_id).await?;
    let reason = audit::clean_reason(body.and_then(|Json(b)| b.reason))?;

    // Only ending a running timeout is an action to log.
    let mut tx = state.db.begin().await?;
    let result = sqlx::query(
        "DELETE FROM member_timeouts WHERE server_id = ? AND user_id = ? AND expires_at > ?",
    )
    .bind(server_id.to_string())
    .bind(target_id.to_string())
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() > 0 {
        audit::record(
            &mut tx,
            server_id,
            ModerationAction::TimeoutRemoval,
            user.id,
            target_id,
            reason.as_deref(),
        )
        .await?;
    }
    tx.commit().await?;

    // Tell everyone the member is no longer muted.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberTimeoutRemoved {
                server_id,
                user_id: target_id,
            },
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// bans (ticket #23)
// ---------------------------------------------------------------------------

/// List the members banned from a server.
async fn list_bans(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<carbonis_protocol::BannedMember>>> {
    let server_id = parse_uuid(&id)?;
    permissions::require_ban_permission(&state, user.id, server_id).await?;

    let rows = sqlx::query(
        "SELECT b.user_id, u.username, b.created_at
         FROM server_bans b JOIN users u ON u.id = b.user_id
         WHERE b.server_id = ? ORDER BY b.created_at DESC",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut bans = Vec::with_capacity(rows.len());
    for row in &rows {
        bans.push(carbonis_protocol::BannedMember {
            user_id: uuid_of(row, "user_id")?,
            username: row.try_get("username").map_err(AppError::Internal)?,
            banned_at: row.try_get("created_at").map_err(AppError::Internal)?,
        });
    }
    Ok(Json(bans))
}

/// Ban a member: record the ban, remove the membership at once and close the
/// member's live connections so they stop receiving server events immediately.
async fn ban_member(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, target_id)): Path<(String, String)>,
    body: Option<Json<ModerationRequest>>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let target_id = parse_uuid(&target_id)?;
    permissions::require_can_ban(&state, user.id, server_id, target_id).await?;
    let reason = audit::clean_reason(body.and_then(|Json(b)| b.reason))?;

    // The target must be a member of the server.
    sqlx::query("SELECT 1 FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;

    let now = now_ms();
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO server_bans (server_id, user_id, actor_id, created_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (server_id, user_id) DO UPDATE SET
           actor_id = excluded.actor_id,
           created_at = excluded.created_at",
    )
    .bind(server_id.to_string())
    .bind(target_id.to_string())
    .bind(user.id.to_string())
    .bind(now)
    .execute(&mut *tx)
    .await?;

    // Remove the membership and role assignments: the member is gone at once.
    sqlx::query("DELETE FROM member_roles WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .execute(&mut *tx)
        .await?;

    audit::record(
        &mut tx,
        server_id,
        ModerationAction::Ban,
        user.id,
        target_id,
        reason.as_deref(),
    )
    .await?;
    tx.commit().await?;

    // Stop the banned user's live connections: their sockets stop receiving
    // server events at once.
    state.hub.close_user(target_id).await;

    // Tell the remaining members the member was banned.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberBanned {
                server_id,
                user_id: target_id,
            },
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// Lift a member's ban: they may join again, by any invite.
async fn unban_member(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, target_id)): Path<(String, String)>,
    body: Option<Json<ModerationRequest>>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let target_id = parse_uuid(&target_id)?;
    permissions::require_ban_permission(&state, user.id, server_id).await?;
    let reason = audit::clean_reason(body.and_then(|Json(b)| b.reason))?;

    let mut tx = state.db.begin().await?;
    let result = sqlx::query("DELETE FROM server_bans WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(target_id.to_string())
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    audit::record(
        &mut tx,
        server_id,
        ModerationAction::Unban,
        user.id,
        target_id,
        reason.as_deref(),
    )
    .await?;
    tx.commit().await?;

    // Tell the members the ban was lifted.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberUnbanned {
                server_id,
                user_id: target_id,
            },
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// Push a role event to every member of the server.
async fn broadcast_role(state: &AppState, server_id: Uuid, event: carbonis_protocol::ServerEvent) {
    let member_ids = permissions::member_ids(state, server_id).await;
    state
        .hub
        .send_to_server(server_id, &member_ids, event)
        .await;
}

/// Refuse a role name another role on the server already uses. `keep` is the
/// role being renamed, which may of course keep its own name.
///
/// The comparison ignores case: "mod" and "Mod" are the same role to anyone
/// reading the member list, so letting both exist would only cause confusion.
async fn ensure_name_free(
    state: &AppState,
    server_id: Uuid,
    name: &str,
    keep: Option<Uuid>,
) -> Result<()> {
    let taken: Option<String> = match keep {
        Some(keep) => {
            sqlx::query_scalar(
                "SELECT name FROM roles
                 WHERE server_id = ? AND name COLLATE NOCASE = ? AND id <> ?",
            )
            .bind(server_id.to_string())
            .bind(name)
            .bind(keep.to_string())
            .fetch_optional(&state.db)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "SELECT name FROM roles WHERE server_id = ? AND name COLLATE NOCASE = ?",
            )
            .bind(server_id.to_string())
            .bind(name)
            .fetch_optional(&state.db)
            .await?
        }
    };
    match taken {
        Some(_) => Err(AppError::Conflict(format!(
            "a role named \"{name}\" already exists on this server"
        ))),
        None => Ok(()),
    }
}

async fn invite_preview(
    State(state): State<AppState>,
    _user: AuthUser,
    Path(code): Path<String>,
) -> Result<Json<Invite>> {
    let row = sqlx::query(
        "SELECT i.code, i.server_id, i.created_at, s.name AS server_name
         FROM invites i JOIN servers s ON s.id = i.server_id
         WHERE i.code = ?",
    )
    .bind(&code)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    Ok(Json(Invite {
        code: row.try_get("code").map_err(AppError::Internal)?,
        server_id: uuid_of(&row, "server_id")?,
        server_name: row.try_get("server_name").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    }))
}

async fn join_by_invite(
    State(state): State<AppState>,
    user: AuthUser,
    Path(code): Path<String>,
) -> Result<Json<ServerDetail>> {
    let invite = sqlx::query(
        "SELECT i.code, i.server_id, i.created_at, s.name AS server_name
         FROM invites i JOIN servers s ON s.id = i.server_id
         WHERE i.code = ?",
    )
    .bind(&code)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let server_id = uuid_of(&invite, "server_id")?;

    // A banned user cannot rejoin, not even with a valid invite.
    let banned: Option<i64> =
        sqlx::query("SELECT 1 FROM server_bans WHERE server_id = ? AND user_id = ?")
            .bind(server_id.to_string())
            .bind(user.id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
    if banned.is_some() {
        return Err(AppError::Denied("you are banned from this server".into()));
    }

    // Joining is idempotent: re-joining an existing membership is a no-op.
    let joined = sqlx::query(
        "INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)
         ON CONFLICT (server_id, user_id) DO NOTHING",
    )
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .bind(now_ms())
    .execute(&state.db)
    .await?;
    if joined.rows_affected() > 0 {
        crate::welcome::member_joined(&state, server_id, user.id).await?;
    }

    let row = sqlx::query(
        "SELECT id, name, owner_id, created_at, verification_level, verification_duration_secs, icon_stored_name
         FROM servers WHERE id = ?",
    )
    .bind(server_id.to_string())
    .fetch_one(&state.db)
    .await?;
    let server = row_to_server(&row)?;

    let channel_rows = sqlx::query(
        "SELECT id, server_id, name, kind, position, created_at FROM channels WHERE server_id = ? ORDER BY position, name",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut channels = Vec::with_capacity(channel_rows.len());
    for row in &channel_rows {
        channels.push(row_to_channel(row)?);
    }

    // The joiner only gets the channels they are allowed to see (ticket
    // #44); the owner sees every channel. A channel locked to a role they do
    // not hold yet stays hidden until onboarding grants it (ticket #32).
    let ctx = permissions::role_context(&state, user.id, server_id).await?;
    let channels = match ctx {
        Some(ctx) => permissions::visible_channels(&state, &ctx, server_id, channels).await?,
        None => Vec::new(),
    };

    let members = members_with_roles(&state, server_id).await?;
    let roles = roles_of(&state, server_id).await?;

    // Tell the joiner what they got, and the others that someone arrived.
    state
        .hub
        .send_to_user(
            user.id,
            carbonis_protocol::ServerEvent::ServerJoined {
                server: server.clone(),
                channels: channels.clone(),
            },
        )
        .await;
    let member = Member {
        user_id: user.id,
        username: user.username.clone(),
        joined_at: now_ms(),
        role_ids: Vec::new(),
        is_bot: false,
        // A member who just joined cannot be timed out yet.
        timeout_until: None,
        avatar_url: crate::avatars::avatar_url_of(&state, user.id).await?,
    };
    let member_ids: Vec<Uuid> = members.iter().map(|m| m.user_id).collect();
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::MemberJoined { server_id, member },
        )
        .await;

    Ok(Json(ServerDetail {
        server,
        channels,
        members,
        roles,
    }))
}

pub(crate) fn parse_uuid(s: &str) -> Result<Uuid> {
    Uuid::parse_str(s).map_err(|_| AppError::NotFound)
}

// ---------------------------------------------------------------------------
// direct messages (ticket #5)
// ---------------------------------------------------------------------------

/// The conversation the two users already share, if any.
///
/// DMs hold exactly two members, so the count check keeps conversations that
/// hold more members (group chats, later) out of the reuse path.
async fn existing_dm(state: &AppState, a: Uuid, b: Uuid) -> Result<Option<(Uuid, i64)>> {
    let row = sqlx::query(
        "SELECT c.id, c.created_at FROM conversations c
         JOIN conversation_members m1 ON m1.conversation_id = c.id AND m1.user_id = ?
         JOIN conversation_members m2 ON m2.conversation_id = c.id AND m2.user_id = ?
         WHERE c.kind = 'dm'
           AND (SELECT COUNT(*) FROM conversation_members WHERE conversation_id = c.id) = 2
         LIMIT 1",
    )
    .bind(a.to_string())
    .bind(b.to_string())
    .fetch_optional(&state.db)
    .await?;
    match row {
        Some(row) => Ok(Some((
            uuid_of(&row, "id")?,
            row.try_get("created_at").map_err(AppError::Internal)?,
        ))),
        None => Ok(None),
    }
}

/// True when both users belong to at least one common server.
pub(crate) async fn share_a_server(state: &AppState, a: Uuid, b: Uuid) -> Result<bool> {
    let row = sqlx::query(
        "SELECT 1 FROM server_members mine
         JOIN server_members theirs ON theirs.server_id = mine.server_id
         WHERE mine.user_id = ? AND theirs.user_id = ?
         LIMIT 1",
    )
    .bind(a.to_string())
    .bind(b.to_string())
    .fetch_optional(&state.db)
    .await?;
    Ok(row.is_some())
}

/// The caller must be a member of the conversation; everyone else is refused.
async fn require_conversation_member(
    state: &AppState,
    conversation_id: Uuid,
    user_id: Uuid,
) -> Result<()> {
    let exists: Option<i64> = sqlx::query("SELECT 1 FROM conversations WHERE id = ?")
        .bind(conversation_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .map(|_| 1);
    if exists.is_none() {
        return Err(AppError::NotFound);
    }
    let member: Option<i64> =
        sqlx::query("SELECT 1 FROM conversation_members WHERE conversation_id = ? AND user_id = ?")
            .bind(conversation_id.to_string())
            .bind(user_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
    if member.is_none() {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

/// Every member of a conversation, by user id.
async fn conversation_member_ids(state: &AppState, conversation_id: Uuid) -> Vec<Uuid> {
    sqlx::query("SELECT user_id FROM conversation_members WHERE conversation_id = ?")
        .bind(conversation_id.to_string())
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            row.try_get::<String, _>("user_id")
                .ok()
                .and_then(|s| Uuid::parse_str(&s).ok())
        })
        .collect()
}

async fn start_dm(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<StartDmRequest>,
) -> Result<(StatusCode, Json<Conversation>)> {
    if body.user_id == user.id {
        return Err(AppError::BadRequest(
            "cannot start a DM with yourself".into(),
        ));
    }
    let other_row = sqlx::query(
        "SELECT id, email, username, created_at, avatar_stored_name FROM users WHERE id = ?",
    )
    .bind(body.user_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let other = row_to_user(&other_row)?;

    // A DM requires a shared server: that is how the two users know each
    // other. Without one, the conversation is refused.
    if !share_a_server(&state, user.id, other.id).await? {
        return Err(AppError::Forbidden);
    }

    // Opening a DM with the same person again reuses the conversation.
    let (id, created_at) = match existing_dm(&state, user.id, other.id).await? {
        Some(found) => found,
        None => {
            let id = Uuid::new_v4();
            let now = now_ms();
            sqlx::query("INSERT INTO conversations (id, kind, created_at) VALUES (?, 'dm', ?)")
                .bind(id.to_string())
                .bind(now)
                .execute(&state.db)
                .await?;
            for member in [user.id, other.id] {
                sqlx::query(
                    "INSERT INTO conversation_members (conversation_id, user_id, joined_at) VALUES (?, ?, ?)",
                )
                .bind(id.to_string())
                .bind(member.to_string())
                .bind(now)
                .execute(&state.db)
                .await?;
            }
            (id, now)
        }
    };

    Ok((
        StatusCode::OK,
        Json(Conversation {
            id,
            kind: "dm".into(),
            name: None,
            recipient: Some(other),
            created_at,
        }),
    ))
}

async fn list_conversations(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<Vec<Conversation>>> {
    // For a DM the "other" member is the recipient; groups have no recipient
    // but carry their name. The subquery picks exactly one other member so a
    // group yields a single row.
    let rows = sqlx::query(
        "SELECT c.id AS conversation_id, c.kind, c.name, c.created_at,
                u.id AS user_id, u.email, u.username, u.created_at AS user_created_at,
                u.avatar_stored_name
         FROM conversations c
         JOIN conversation_members me ON me.conversation_id = c.id AND me.user_id = ?
         LEFT JOIN conversation_members other
           ON other.conversation_id = c.id
          AND other.user_id = (
              SELECT cm.user_id FROM conversation_members cm
              WHERE cm.conversation_id = c.id AND cm.user_id <> ?
              LIMIT 1
          )
         LEFT JOIN users u ON u.id = other.user_id
         ORDER BY c.created_at",
    )
    .bind(user.id.to_string())
    .bind(user.id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut conversations = Vec::with_capacity(rows.len());
    for row in &rows {
        let kind: String = row.try_get("kind").map_err(AppError::Internal)?;
        let recipient = if kind == "dm" {
            let id = uuid_of(row, "user_id")?;
            let avatar: Option<String> = row
                .try_get("avatar_stored_name")
                .map_err(AppError::Internal)?;
            Some(User {
                id,
                email: row.try_get("email").map_err(AppError::Internal)?,
                username: row.try_get("username").map_err(AppError::Internal)?,
                created_at: row.try_get("user_created_at").map_err(AppError::Internal)?,
                avatar_url: crate::avatars::avatar_url(id, avatar.as_deref()),
            })
        } else {
            None
        };
        conversations.push(Conversation {
            id: uuid_of(row, "conversation_id")?,
            kind,
            name: row.try_get("name").map_err(AppError::Internal)?,
            recipient,
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        });
    }
    Ok(Json(conversations))
}

/// The columns every conversation-message query selects.
const CONVERSATION_MESSAGE_SELECT: &str =
    "SELECT m.id, m.conversation_id, m.sender_id, m.content, m.created_at,
               u.username AS sender_name
        FROM dm_messages m
        JOIN users u ON u.id = m.sender_id";

fn row_to_conversation_message(row: &sqlx::sqlite::SqliteRow) -> Result<ConversationMessage> {
    Ok(ConversationMessage {
        id: row.try_get("id").map_err(AppError::Internal)?,
        conversation_id: uuid_of(row, "conversation_id")?,
        sender_id: uuid_of(row, "sender_id")?,
        sender_name: row.try_get("sender_name").map_err(AppError::Internal)?,
        content: row.try_get("content").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    })
}

async fn list_conversation_messages(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Query(query): Query<MessagesQuery>,
) -> Result<Json<ConversationMessagesResponse>> {
    let conversation_id = parse_uuid(&id)?;
    require_conversation_member(&state, conversation_id, user.id).await?;
    let limit = query.limit.unwrap_or(50).clamp(1, 100);

    // Catch-up mode: everything newer than `since`, oldest first.
    if let Some(since) = query.since {
        let rows = sqlx::query(&format!(
            "{CONVERSATION_MESSAGE_SELECT}
             WHERE m.conversation_id = ? AND m.id > ?
             ORDER BY m.id ASC LIMIT ?",
        ))
        .bind(conversation_id.to_string())
        .bind(since)
        .bind(limit)
        .fetch_all(&state.db)
        .await?;
        let messages = rows
            .iter()
            .map(row_to_conversation_message)
            .collect::<Result<_>>()?;
        return Ok(Json(ConversationMessagesResponse {
            messages,
            has_more: false,
        }));
    }

    let rows = if let Some(before) = query.before {
        sqlx::query(&format!(
            "{CONVERSATION_MESSAGE_SELECT}
             WHERE m.conversation_id = ? AND m.id < ?
             ORDER BY m.id DESC LIMIT ?",
        ))
        .bind(conversation_id.to_string())
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query(&format!(
            "{CONVERSATION_MESSAGE_SELECT}
             WHERE m.conversation_id = ?
             ORDER BY m.id DESC LIMIT ?",
        ))
        .bind(conversation_id.to_string())
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    };

    let has_more = rows.len() as i64 > limit;
    let mut messages: Vec<ConversationMessage> = rows
        .iter()
        .take(limit as usize)
        .map(row_to_conversation_message)
        .collect::<Result<_>>()?;
    messages.reverse(); // oldest first
    Ok(Json(ConversationMessagesResponse { messages, has_more }))
}

async fn send_conversation_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<ConversationMessage>)> {
    let conversation_id = parse_uuid(&id)?;
    require_conversation_member(&state, conversation_id, user.id).await?;

    let content = body.content.trim();
    if content.is_empty() || content.len() > MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            MAX_MESSAGE_LEN
        )));
    }

    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO dm_messages (conversation_id, sender_id, content, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(conversation_id.to_string())
    .bind(user.id.to_string())
    .bind(content)
    .bind(now)
    .execute(&state.db)
    .await?;

    let message = ConversationMessage {
        id: result.last_insert_rowid(),
        conversation_id,
        sender_id: user.id,
        sender_name: user.username.clone(),
        content: content.to_string(),
        created_at: now,
    };

    // Live delivery to every connected socket of both participants.
    let members = conversation_member_ids(&state, conversation_id).await;
    for member in members {
        state
            .hub
            .send_to_user(
                member,
                carbonis_protocol::ServerEvent::DmMessageCreated {
                    conversation_id,
                    message: message.clone(),
                },
            )
            .await;
    }

    Ok((StatusCode::CREATED, Json(message)))
}

// ---------------------------------------------------------------------------
// group chats (ticket #22)
// ---------------------------------------------------------------------------

/// Create a group chat with two or more other users. Every invited user must
/// share a server with the creator, the same rule DMs use.
async fn create_group(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateGroupRequest>,
) -> Result<(StatusCode, Json<Conversation>)> {
    let name = match &body.name {
        Some(raw) => {
            clean_name(raw).ok_or_else(|| AppError::BadRequest("invalid group name".into()))?
        }
        None => "Group".to_string(),
    };

    // At least two distinct users, none of them the creator.
    let mut invited: Vec<Uuid> = Vec::new();
    for id in &body.user_ids {
        if *id == user.id {
            return Err(AppError::BadRequest(
                "cannot add yourself to the group".into(),
            ));
        }
        if !invited.contains(id) {
            invited.push(*id);
        }
    }
    if invited.len() < 2 {
        return Err(AppError::BadRequest(
            "a group needs at least two other users".into(),
        ));
    }

    for id in &invited {
        let exists: Option<i64> = sqlx::query("SELECT 1 FROM users WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
        if exists.is_none() {
            return Err(AppError::NotFound);
        }
        if !share_a_server(&state, user.id, *id).await? {
            return Err(AppError::Forbidden);
        }
    }

    let id = Uuid::new_v4();
    let now = now_ms();
    sqlx::query("INSERT INTO conversations (id, kind, name, created_at) VALUES (?, 'group', ?, ?)")
        .bind(id.to_string())
        .bind(&name)
        .bind(now)
        .execute(&state.db)
        .await?;
    for member in std::iter::once(user.id).chain(invited.iter().copied()) {
        sqlx::query(
            "INSERT INTO conversation_members (conversation_id, user_id, joined_at) VALUES (?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(member.to_string())
        .bind(now)
        .execute(&state.db)
        .await?;
    }

    Ok((
        StatusCode::CREATED,
        Json(Conversation {
            id,
            kind: "group".into(),
            name: Some(name),
            recipient: None,
            created_at: now,
        }),
    ))
}

/// The members of a conversation, oldest join first. Members only.
async fn list_conversation_members(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<ConversationMember>>> {
    let conversation_id = parse_uuid(&id)?;
    require_conversation_member(&state, conversation_id, user.id).await?;
    let rows = sqlx::query(
        "SELECT cm.user_id, cm.joined_at, u.username
         FROM conversation_members cm
         JOIN users u ON u.id = cm.user_id
         WHERE cm.conversation_id = ?
         ORDER BY cm.joined_at",
    )
    .bind(conversation_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let members = rows
        .iter()
        .map(|row| {
            Ok(ConversationMember {
                user_id: uuid_of(row, "user_id")?,
                username: row.try_get("username").map_err(AppError::Internal)?,
                joined_at: row.try_get("joined_at").map_err(AppError::Internal)?,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Json(members))
}

/// Add a user to a group chat. Any member may add; the added user must share
/// a server with the caller. Adding an existing member is a no-op.
async fn add_conversation_member(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<AddConversationMemberRequest>,
) -> Result<(StatusCode, Json<ConversationMember>)> {
    let conversation_id = parse_uuid(&id)?;
    require_conversation_member(&state, conversation_id, user.id).await?;

    let kind: String = sqlx::query("SELECT kind FROM conversations WHERE id = ?")
        .bind(conversation_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .map(|row| row.try_get("kind").unwrap_or_default())
        .unwrap_or_default();
    if kind != "group" {
        return Err(AppError::BadRequest(
            "cannot add members to a direct message".into(),
        ));
    }
    if body.user_id == user.id {
        return Err(AppError::BadRequest(
            "you are already a member of the group".into(),
        ));
    }

    let exists: Option<i64> = sqlx::query("SELECT 1 FROM users WHERE id = ?")
        .bind(body.user_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .map(|_| 1);
    if exists.is_none() {
        return Err(AppError::NotFound);
    }
    if !share_a_server(&state, user.id, body.user_id).await? {
        return Err(AppError::Forbidden);
    }

    let now = now_ms();
    sqlx::query(
        "INSERT OR IGNORE INTO conversation_members (conversation_id, user_id, joined_at) VALUES (?, ?, ?)",
    )
    .bind(conversation_id.to_string())
    .bind(body.user_id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    let row = sqlx::query(
        "SELECT cm.user_id, cm.joined_at, u.username
         FROM conversation_members cm
         JOIN users u ON u.id = cm.user_id
         WHERE cm.conversation_id = ? AND cm.user_id = ?",
    )
    .bind(conversation_id.to_string())
    .bind(body.user_id.to_string())
    .fetch_one(&state.db)
    .await?;
    let member = ConversationMember {
        user_id: uuid_of(&row, "user_id")?,
        username: row.try_get("username").map_err(AppError::Internal)?,
        joined_at: row.try_get("joined_at").map_err(AppError::Internal)?,
    };
    Ok((StatusCode::CREATED, Json(member)))
}

/// Leave a conversation. The member stops receiving its messages and can no
/// longer read or post in it.
async fn leave_conversation(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    let conversation_id = parse_uuid(&id)?;
    require_conversation_member(&state, conversation_id, user.id).await?;
    sqlx::query("DELETE FROM conversation_members WHERE conversation_id = ? AND user_id = ?")
        .bind(conversation_id.to_string())
        .bind(user.id.to_string())
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// scheduled events (ticket #14)
// ---------------------------------------------------------------------------

/// The server's upcoming events, soonest first. Any member may see them; each
/// client formats `starts_at` in its own time zone.
async fn list_events(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<ScheduledEvent>>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let rows = sqlx::query(
        "SELECT id FROM events
         WHERE server_id = ? AND starts_at >= ?
         ORDER BY starts_at ASC
         LIMIT 200",
    )
    .bind(server_id.to_string())
    .bind(now_ms())
    .fetch_all(&state.db)
    .await?;

    let mut events = Vec::with_capacity(rows.len());
    for row in &rows {
        let event_id = uuid_of(row, "id")?;
        if let Some(event) = crate::events::load_event(&state, &event_id.to_string()).await {
            events.push(event);
        }
    }
    Ok(Json(events))
}

/// Create an event. Needs [`Permissions::MANAGE_EVENTS`] (or ownership).
async fn create_event(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<CreateEventRequest>,
) -> Result<(StatusCode, Json<ScheduledEvent>)> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ManageEvents, server_id, None).await?;

    let name = clean_name(&body.name).ok_or_else(|| AppError::BadRequest("invalid name".into()))?;
    if body.starts_at <= 0 {
        return Err(AppError::BadRequest("a start time is required".into()));
    }
    let channel_id = match body.channel_id {
        Some(channel_id) => {
            // The channel has to belong to this server.
            let ok = sqlx::query("SELECT 1 FROM channels WHERE id = ? AND server_id = ?")
                .bind(channel_id.to_string())
                .bind(server_id.to_string())
                .fetch_optional(&state.db)
                .await?;
            if ok.is_none() {
                return Err(AppError::NotFound);
            }
            Some(channel_id)
        }
        None => None,
    };
    let place = clean_optional(&body.place);

    let event_id = Uuid::new_v4();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO events (id, server_id, name, description, starts_at, channel_id, place, created_by, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(event_id.to_string())
    .bind(server_id.to_string())
    .bind(&name)
    .bind(body.description.trim())
    .bind(body.starts_at)
    .bind(channel_id.map(|c| c.to_string()))
    .bind(place)
    .bind(user.id.to_string())
    .bind(now)
    .execute(&state.db)
    .await?;

    let event = crate::events::load_event(&state, &event_id.to_string())
        .await
        .ok_or(AppError::NotFound)?;
    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::EventCreated {
            server_id,
            event: event.clone(),
        },
    )
    .await;
    Ok((StatusCode::CREATED, Json(event)))
}

/// Edit an event. Only the fields present in the body change.
async fn update_event(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, event_id)): Path<(String, String)>,
    Json(body): Json<UpdateEventRequest>,
) -> Result<Json<ScheduledEvent>> {
    let server_id = parse_uuid(&id)?;
    let event_id = parse_uuid(&event_id)?;
    permissions::check(&state, user.id, Action::ManageEvents, server_id, None).await?;

    let row = sqlx::query(
        "SELECT name, description, starts_at, channel_id, place FROM events
         WHERE id = ? AND server_id = ?",
    )
    .bind(event_id.to_string())
    .bind(server_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;

    let current_name: String = row.try_get("name").unwrap_or_default();
    let current_description: String = row.try_get("description").unwrap_or_default();
    let current_start: i64 = row.try_get("starts_at").unwrap_or(0);
    let current_channel: Option<String> = row.try_get("channel_id").ok().flatten();
    let current_place: Option<String> = row.try_get("place").ok().flatten();

    let name = match &body.name {
        Some(name) => {
            clean_name(name).ok_or_else(|| AppError::BadRequest("invalid name".into()))?
        }
        None => current_name,
    };
    let description = body
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or(&current_description)
        .to_string();
    let starts_at = match body.starts_at {
        Some(starts_at) if starts_at > 0 => starts_at,
        Some(_) => return Err(AppError::BadRequest("a start time is required".into())),
        None => current_start,
    };
    // `clear_channel` removes the channel; otherwise an absent `channel_id`
    // keeps the current one and a present one replaces it.
    let channel_id = if body.clear_channel {
        None
    } else {
        match body.channel_id {
            Some(channel_id) => {
                let ok = sqlx::query("SELECT 1 FROM channels WHERE id = ? AND server_id = ?")
                    .bind(channel_id.to_string())
                    .bind(server_id.to_string())
                    .fetch_optional(&state.db)
                    .await?;
                if ok.is_none() {
                    return Err(AppError::NotFound);
                }
                Some(channel_id.to_string())
            }
            None => current_channel,
        }
    };
    let place = match body.place.as_deref() {
        Some(place) => clean_optional(&Some(place.to_string())),
        None => current_place,
    };

    sqlx::query(
        "UPDATE events SET name = ?, description = ?, starts_at = ?, channel_id = ?, place = ?,
                notified = CASE WHEN starts_at = ? THEN notified ELSE 0 END
         WHERE id = ? AND server_id = ?",
    )
    .bind(&name)
    .bind(&description)
    .bind(starts_at)
    .bind(channel_id)
    .bind(place)
    .bind(current_start)
    .bind(event_id.to_string())
    .bind(server_id.to_string())
    .execute(&state.db)
    .await?;

    let event = crate::events::load_event(&state, &event_id.to_string())
        .await
        .ok_or(AppError::NotFound)?;
    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::EventUpdated {
            server_id,
            event: event.clone(),
        },
    )
    .await;
    Ok(Json(event))
}

/// Cancel an event: it is removed and disappears from every member's list.
async fn cancel_event(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, event_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let event_id = parse_uuid(&event_id)?;
    permissions::check(&state, user.id, Action::ManageEvents, server_id, None).await?;

    let result = sqlx::query("DELETE FROM events WHERE id = ? AND server_id = ?")
        .bind(event_id.to_string())
        .bind(server_id.to_string())
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }

    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::EventDeleted {
            server_id,
            event_id,
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Mark or unmark the caller's interest in an event. Any member may do this.
async fn set_event_interest(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, event_id)): Path<(String, String)>,
    Json(body): Json<SetInterestRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let event_id = parse_uuid(&event_id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let exists = sqlx::query("SELECT 1 FROM events WHERE id = ? AND server_id = ?")
        .bind(event_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    if exists.is_none() {
        return Err(AppError::NotFound);
    }

    if body.interested {
        sqlx::query("INSERT OR IGNORE INTO event_interests (event_id, user_id) VALUES (?, ?)")
            .bind(event_id.to_string())
            .bind(user.id.to_string())
            .execute(&state.db)
            .await?;
    } else {
        sqlx::query("DELETE FROM event_interests WHERE event_id = ? AND user_id = ?")
            .bind(event_id.to_string())
            .bind(user.id.to_string())
            .execute(&state.db)
            .await?;
    }

    broadcast_role(
        &state,
        server_id,
        carbonis_protocol::ServerEvent::EventInterest {
            server_id,
            event_id,
            user_id: user.id,
            interested: body.interested,
        },
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Trim a free-text field; empty becomes `None`.
fn clean_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// search (ticket #6)
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub struct SearchQuery {
    /// The words to look for. Quoted and escaped by the search module, so
    /// quotes and operators in the input are searched for literally.
    pub q: String,
    pub limit: Option<i64>,
}

/// Full-text search over the messages the caller may see: channels, threads
/// and DMs. Every hit is permission-filtered on the server (NFR-2).
async fn search_messages(
    State(state): State<AppState>,
    user: AuthUser,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Vec<carbonis_protocol::SearchHit>>> {
    let limit = query.limit.unwrap_or(50);
    Ok(Json(
        crate::search::search(&state, user.id, &query.q, limit).await?,
    ))
}
