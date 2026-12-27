//! Password hashing (argon2id), sessions, and the `AuthUser` extractor that
//! authenticates every HTTP request.

use axum::{extract::FromRequestParts, http::request::Parts};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    error::{AppError, Result},
    state::AppState,
};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use rand::RngCore;

/// Sessions live this long; the client keeps its token across restarts.
const SESSION_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000; // 90 days

/// Hash a password with argon2id. Returns a PHC string that carries the salt.
pub fn hash_password(password: &str) -> Result<String> {
    // 16 random bytes of salt, base64-encoded into a SaltString. (We generate
    // the bytes ourselves rather than relying on a re-exported OsRng.)
    let mut salt_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut salt_bytes);
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| AppError::Internal(sqlx::Error::Protocol(e.to_string())))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| AppError::Internal(sqlx::Error::Protocol(e.to_string())))?;
    Ok(hash.to_string())
}

/// Check a password against a stored hash. Constant-time inside argon2.
pub fn verify_password(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

/// Create a session token for `user_id` and store it.
pub async fn create_session(state: &AppState, user_id: Uuid) -> Result<String> {
    // 32 random bytes, hex-encoded: a 64-character token with 256 bits of
    // entropy.
    let token = generate_token();
    let now = now_ms();
    sqlx::query(
        "INSERT INTO sessions (token, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(&token)
    .bind(user_id.to_string())
    .bind(now)
    .bind(now + SESSION_TTL_MS)
    .execute(&state.db)
    .await?;
    Ok(token)
}

pub async fn delete_session(state: &AppState, token: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE token = ?")
        .bind(token)
        .execute(&state.db)
        .await?;
    Ok(())
}

/// Generate a fresh 256-bit token (32 random bytes, hex-encoded).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Resolve a bearer token to its user, or `None` when it is unknown or
/// expired. Accepts both session tokens (users) and bot tokens (bots).
///
/// A bot authenticates exactly like a user: once the token resolves to a
/// user id, every permission check downstream treats it as an ordinary
/// member.
pub async fn lookup_user_by_token(state: &AppState, token: &str) -> Result<Option<(Uuid, String)>> {
    let row = sqlx::query(
        "SELECT u.id, u.username FROM sessions s
         JOIN users u ON u.id = s.user_id
         WHERE s.token = ? AND s.expires_at > ?",
    )
    .bind(token)
    .bind(now_ms())
    .fetch_optional(&state.db)
    .await?;
    if let Some(row) = row {
        return Ok(Some(row_to_id_username(&row)?));
    }
    let row = sqlx::query(
        "SELECT u.id, u.username FROM bots b
         JOIN users u ON u.id = b.id
         WHERE b.token = ?",
    )
    .bind(token)
    .fetch_optional(&state.db)
    .await?;
    match row {
        Some(row) => Ok(Some(row_to_id_username(&row)?)),
        None => Ok(None),
    }
}

fn row_to_id_username(row: &sqlx::sqlite::SqliteRow) -> Result<(Uuid, String)> {
    let id_str: String = row.try_get("id").map_err(AppError::Internal)?;
    let id = Uuid::parse_str(&id_str).map_err(|_| AppError::Unauthenticated)?;
    let username: String = row.try_get("username").map_err(AppError::Internal)?;
    Ok((id, username))
}

/// The authenticated user of a request. Fails with 401 when the bearer token
/// is missing, unknown or expired.
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub id: Uuid,
    pub username: String,
    pub token: String,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self> {
        let header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(AppError::Unauthenticated)?;

        let (id, username) = lookup_user_by_token(state, header)
            .await?
            .ok_or(AppError::Unauthenticated)?;

        Ok(AuthUser {
            id,
            username,
            token: header.to_string(),
        })
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
