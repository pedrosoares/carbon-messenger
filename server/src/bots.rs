//! The developer API for bots (ticket #15).
//!
//! A bot is an ordinary user row with `is_bot = 1` plus a row in `bots` that
//! links it to its owner and holds its token. The token is the bot's only
//! credential: it authenticates HTTP requests as a bearer token and live
//! WebSocket connections via `?token=`, exactly like a user session. From
//! there the bot is a member like any other — it reads and posts only where
//! its roles allow, and the server owner adds it to a server with
//! `POST /api/servers/{server_id}/bots/{bot_id}`.
//!
//! Resetting the token replaces it in the database and closes the bot's live
//! connections, so the old token stops working everywhere at once.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::post,
    Json, Router,
};
use carbonis_protocol::{Bot, CreateBotRequest, Member, ServerEvent};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{self, now_ms, AuthUser},
    error::{AppError, Result},
    permissions, routes,
    state::AppState,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/bots", post(create_bot).get(list_bots))
        .route("/api/bots/{bot_id}/reset-token", post(reset_bot_token))
        .route(
            "/api/servers/{server_id}/bots/{bot_id}",
            post(add_bot_to_server),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn row_to_bot(row: &sqlx::sqlite::SqliteRow, token: Option<String>) -> Result<Bot> {
    Ok(Bot {
        id: routes::uuid_of(row, "id")?,
        username: row.try_get("username").map_err(AppError::Internal)?,
        owner_id: routes::uuid_of(row, "owner_id")?,
        created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        token,
    })
}

/// The bot row for `bot_id`, or `None` when no such bot exists.
async fn bot_row(state: &AppState, bot_id: Uuid) -> Result<Option<sqlx::sqlite::SqliteRow>> {
    let row = sqlx::query(
        "SELECT b.id, b.owner_id, b.created_at, u.username FROM bots b
         JOIN users u ON u.id = b.id
         WHERE b.id = ?",
    )
    .bind(bot_id.to_string())
    .fetch_optional(&state.db)
    .await?;
    Ok(row)
}

// ---------------------------------------------------------------------------
// endpoints
// ---------------------------------------------------------------------------

/// Create a bot owned by the caller. The token is returned once, here; the
/// list endpoint never shows it again.
async fn create_bot(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<CreateBotRequest>,
) -> Result<(StatusCode, Json<Bot>)> {
    let name = routes::clean_name(&body.name)
        .ok_or_else(|| AppError::BadRequest("invalid name".into()))?;

    let id = Uuid::new_v4();
    let token = auth::generate_token();
    let now = now_ms();

    // A bot is a user row so it can be a member and post messages like one.
    // Its email is a placeholder that can never be used to sign in, and its
    // password is a random secret nobody knows — stored as a salted hash
    // like every other password (NFR-2).
    let email = format!("bot-{id}@bots.carbonis.invalid");
    let password_hash = auth::hash_password(&auth::generate_token())?;

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO users (id, email, username, password_hash, created_at, is_bot)
         VALUES (?, ?, ?, ?, ?, 1)",
    )
    .bind(id.to_string())
    .bind(&email)
    .bind(&name)
    .bind(&password_hash)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO bots (id, owner_id, token, created_at) VALUES (?, ?, ?, ?)")
        .bind(id.to_string())
        .bind(user.id.to_string())
        .bind(&token)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let bot = Bot {
        id,
        username: name,
        owner_id: user.id,
        created_at: now,
        token: Some(token),
    };
    Ok((StatusCode::CREATED, Json(bot)))
}

/// The bots the caller owns. Tokens are never returned here.
async fn list_bots(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Bot>>> {
    let rows = sqlx::query(
        "SELECT b.id, b.owner_id, b.created_at, u.username FROM bots b
         JOIN users u ON u.id = b.id
         WHERE b.owner_id = ?
         ORDER BY b.created_at",
    )
    .bind(user.id.to_string())
    .fetch_all(&state.db)
    .await?;
    let mut bots = Vec::with_capacity(rows.len());
    for row in &rows {
        bots.push(row_to_bot(row, None)?);
    }
    Ok(Json(bots))
}

/// Replace a bot's token. Only the owner may do this. The old token stops
/// working immediately: HTTP requests are refused and live connections are
/// closed.
async fn reset_bot_token(
    State(state): State<AppState>,
    user: AuthUser,
    Path(bot_id): Path<String>,
) -> Result<Json<Bot>> {
    let bot_id = routes::parse_uuid(&bot_id)?;
    // 404 for bots that do not exist or belong to someone else, so the
    // endpoint does not leak which bot ids are real.
    let row = bot_row(&state, bot_id).await?.ok_or(AppError::NotFound)?;
    let owner = routes::uuid_of(&row, "owner_id")?;
    if owner != user.id {
        return Err(AppError::NotFound);
    }

    let token = auth::generate_token();
    sqlx::query("UPDATE bots SET token = ? WHERE id = ?")
        .bind(&token)
        .bind(bot_id.to_string())
        .execute(&state.db)
        .await?;

    // Drop the bot's live connections: the old token is dead now.
    state.hub.close_user(bot_id).await;

    Ok(Json(row_to_bot(&row, Some(token))?))
}

/// Add one of the caller's bots to a server they manage. The bot joins as an
/// ordinary member with the server's default permissions (`@everyone`).
async fn add_bot_to_server(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, bot_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<Member>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let bot_id = routes::parse_uuid(&bot_id)?;

    // Only someone who manages the server may add a bot to it.
    permissions::check(
        &state,
        user.id,
        permissions::Action::ManageServer,
        server_id,
        None,
    )
    .await?;

    // The bot must exist and belong to the caller.
    let row = bot_row(&state, bot_id).await?.ok_or(AppError::NotFound)?;
    let owner = routes::uuid_of(&row, "owner_id")?;
    if owner != user.id {
        return Err(AppError::Denied("you do not own this bot".into()));
    }
    let username: String = row.try_get("username").map_err(AppError::Internal)?;

    let result = sqlx::query(
        "INSERT INTO server_members (server_id, user_id, joined_at) VALUES (?, ?, ?)
         ON CONFLICT (server_id, user_id) DO NOTHING",
    )
    .bind(server_id.to_string())
    .bind(bot_id.to_string())
    .bind(now_ms())
    .execute(&state.db)
    .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::Conflict(
            "bot is already a member of this server".into(),
        ));
    }

    let member = Member {
        user_id: bot_id,
        username,
        joined_at: now_ms(),
        role_ids: Vec::new(),
        is_bot: true,
        // A bot that just joined cannot be timed out yet.
        timeout_until: None,
        avatar_url: crate::avatars::avatar_url_of(&state, bot_id).await?,
    };

    // Tell the server a bot arrived, so member lists update live.
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            ServerEvent::MemberJoined {
                server_id,
                member: member.clone(),
            },
        )
        .await;

    Ok((StatusCode::CREATED, Json(member)))
}
