//! REST API. Every handler authenticates through the `AuthUser` extractor and
//! authorizes through [`crate::permissions::check`].

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use carbonis_protocol::{
    AuthResponse, Channel, ChannelKind, CreateChannelRequest, CreateServerRequest, Invite,
    LoginRequest, Member, Message, MessagesResponse, RegisterRequest, SendMessageRequest, Server,
    ServerDetail, User,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{self, now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    state::AppState,
    ws,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/register", post(register))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/me", get(me))
        .route("/api/servers", post(create_server).get(list_servers))
        .route("/api/servers/{id}", get(server_detail))
        .route("/api/servers/{id}/channels", post(create_channel))
        .route(
            "/api/servers/{id}/channels/{channel_id}/messages",
            get(list_messages).post(send_message),
        )
        .route("/api/servers/{id}/invites", post(create_invite))
        .route("/api/invites/{code}", get(invite_preview))
        .route("/api/invites/{code}/join", post(join_by_invite))
        .route("/api/ws", get(ws::ws_handler))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn row_to_user(row: &sqlx::sqlite::SqliteRow) -> Result<User> {
    Ok(User {
        id: uuid_of(row, "id")?,
        email: row.try_get("email").map_err(AppError::Internal)?,
        username: row.try_get("username").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    })
}

fn uuid_of(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Uuid> {
    let s: String = row.try_get(column).map_err(AppError::Internal)?;
    Uuid::parse_str(&s)
        .map_err(|_| AppError::Internal(sqlx::Error::Protocol(format!("bad uuid in {column}"))))
}

fn row_to_server(row: &sqlx::sqlite::SqliteRow) -> Result<Server> {
    Ok(Server {
        id: uuid_of(row, "id")?,
        name: row.try_get("name").map_err(AppError::Internal)?,
        owner_id: uuid_of(row, "owner_id")?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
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

fn row_to_message(row: &sqlx::sqlite::SqliteRow) -> Result<Message> {
    Ok(Message {
        id: row.try_get("id").map_err(AppError::Internal)?,
        channel_id: uuid_of(row, "channel_id")?,
        author_id: uuid_of(row, "author_id")?,
        author_name: row.try_get("author_name").map_err(AppError::Internal)?,
        content: row.try_get("content").map_err(AppError::Internal)?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
    })
}

fn row_to_member(row: &sqlx::sqlite::SqliteRow) -> Result<Member> {
    Ok(Member {
        user_id: uuid_of(row, "user_id")?,
        username: row.try_get("username").map_err(AppError::Internal)?,
        joined_at: row.try_get("joined_at").map_err(AppError::Internal)?,
    })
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

fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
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
        "SELECT id, email, username, password_hash, created_at FROM users WHERE email = ?",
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
    let row = sqlx::query("SELECT id, email, username, created_at FROM users WHERE id = ?")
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
    tx.commit().await?;

    let server = Server {
        id,
        name,
        owner_id: user.id,
        created_at: now,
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

async fn list_servers(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Server>>> {
    let rows = sqlx::query(
        "SELECT s.id, s.name, s.owner_id, s.created_at FROM servers s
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

    let row = sqlx::query("SELECT id, name, owner_id, created_at FROM servers WHERE id = ?")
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

    let member_rows = sqlx::query(
        "SELECT m.user_id, m.joined_at, u.username FROM server_members m
         JOIN users u ON u.id = m.user_id
         WHERE m.server_id = ?
         ORDER BY m.joined_at",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut members = Vec::with_capacity(member_rows.len());
    for row in &member_rows {
        members.push(row_to_member(row)?);
    }

    Ok(Json(ServerDetail {
        server,
        channels,
        members,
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
        })
        .bind(channel.position)
        .bind(channel.created_at)
        .execute(&state.db)
        .await?;

    let members = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &members,
            carbonis_protocol::ServerEvent::ChannelCreated {
                server_id,
                channel: channel.clone(),
            },
        )
        .await;
    Ok((StatusCode::CREATED, Json(channel)))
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
    pub limit: Option<i64>,
}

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
        let rows = sqlx::query(
            "SELECT m.id, m.channel_id, m.author_id, m.content, m.created_at, u.username AS author_name
             FROM messages m JOIN users u ON u.id = m.author_id
             WHERE m.channel_id = ? AND m.id > ?
             ORDER BY m.id ASC LIMIT ?",
        )
        .bind(channel_id.to_string())
        .bind(since)
        .bind(limit)
        .fetch_all(&state.db)
        .await?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in &rows {
            messages.push(row_to_message(row)?);
        }
        return Ok(Json(MessagesResponse {
            messages,
            has_more: false,
        }));
    }

    let rows = if let Some(before) = query.before {
        sqlx::query(
            "SELECT m.id, m.channel_id, m.author_id, m.content, m.created_at, u.username AS author_name
             FROM messages m JOIN users u ON u.id = m.author_id
             WHERE m.channel_id = ? AND m.id < ?
             ORDER BY m.id DESC LIMIT ?",
        )
        .bind(channel_id.to_string())
        .bind(before)
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?
    } else {
        sqlx::query(
            "SELECT m.id, m.channel_id, m.author_id, m.content, m.created_at, u.username AS author_name
             FROM messages m JOIN users u ON u.id = m.author_id
             WHERE m.channel_id = ?
             ORDER BY m.id DESC LIMIT ?",
        )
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
    Ok(Json(MessagesResponse { messages, has_more }))
}

const MAX_MESSAGE_LEN: usize = 2000;

async fn send_message(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<SendMessageRequest>,
) -> Result<(StatusCode, Json<Message>)> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    permissions::check(
        &state,
        user.id,
        Action::PostMessage,
        server_id,
        Some(channel_id),
    )
    .await?;

    let content = body.content.trim();
    if content.is_empty() || content.len() > MAX_MESSAGE_LEN {
        return Err(AppError::BadRequest(format!(
            "message must be 1-{} characters",
            MAX_MESSAGE_LEN
        )));
    }

    let now = now_ms();
    let result = sqlx::query(
        "INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (?, ?, ?, ?)",
    )
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(content)
    .bind(now)
    .execute(&state.db)
    .await?;
    let message_id = result.last_insert_rowid();

    let message = Message {
        id: message_id,
        channel_id,
        author_id: user.id,
        author_name: user.username.clone(),
        content: content.to_string(),
        created_at: now,
    };

    // Live fan-out to every member of the server. Membership was just checked
    // above, and the hub only delivers to members' sockets.
    let members = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &members,
            carbonis_protocol::ServerEvent::MessageCreated {
                server_id,
                channel_id,
                message: message.clone(),
            },
        )
        .await;

    Ok((StatusCode::CREATED, Json(message)))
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

    // Joining is idempotent: re-joining an existing membership is a no-op.
    sqlx::query(
        "INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)
         ON CONFLICT (server_id, user_id) DO NOTHING",
    )
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .bind(now_ms())
    .execute(&state.db)
    .await?;

    let row = sqlx::query("SELECT id, name, owner_id, created_at FROM servers WHERE id = ?")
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

    let member_rows = sqlx::query(
        "SELECT m.user_id, m.joined_at, u.username FROM server_members m
         JOIN users u ON u.id = m.user_id
         WHERE m.server_id = ?
         ORDER BY m.joined_at",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut members = Vec::with_capacity(member_rows.len());
    for row in &member_rows {
        members.push(row_to_member(row)?);
    }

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
    }))
}

fn parse_uuid(s: &str) -> Result<Uuid> {
    Uuid::parse_str(s).map_err(|_| AppError::NotFound)
}
