//! Profile pictures and server icons (ticket #69).
//!
//! A user sets a picture on their own profile; the server owner sets a picture
//! (icon) for a server. Both replace the initials wherever the user or server
//! is shown.
//!
//! - `PUT /api/me/avatar` and `DELETE /api/me/avatar`: the signed-in user
//!   uploads (multipart, field `file`) or removes their own picture.
//! - `GET /api/users/{user_id}/avatar`: the picture bytes. Visible to the user
//!   and to anyone who shares a server with them; 404 otherwise or when there
//!   is no picture.
//! - `PUT /api/servers/{id}/icon` and `DELETE /api/servers/{id}/icon`: the
//!   server owner (`Action::ManageServer`) sets or removes the icon.
//! - `GET /api/servers/{id}/icon`: the icon bytes, visible to members of the
//!   server (`Action::ViewServer`).
//!
//! Only PNG, JPEG and WebP are accepted, detected from the file's magic bytes
//! (never the file name or the uploaded content type). The size limit is
//! `CARBONIS_MAX_AVATAR_BYTES`. Files are stored in the attachment storage
//! directory under a generated name. After a change, a live event is sent to
//! the users who can see it, so open clients update without reconnecting.

use axum::{
    body::Body,
    extract::{multipart::Multipart, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, put},
    Router,
};
use carbonis_protocol::ServerEvent;
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes::parse_uuid,
    state::AppState,
    uploads,
};

/// The multipart field name the picture is uploaded under (as for attachments).
const FILE_FIELD: &str = "file";

/// The routes of this module. Uploads carry a raised body limit so the
/// configured picture size limit, not axum's default, decides what is refused.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/me/avatar",
            put(upload_avatar)
                .delete(remove_avatar)
                .layer(axum::extract::DefaultBodyLimit::max(
                    uploads::upload_body_limit(state.max_avatar_bytes),
                )),
        )
        .route("/api/users/{user_id}/avatar", get(get_user_avatar))
        .route(
            "/api/servers/{id}/icon",
            get(get_server_icon)
                .put(upload_icon)
                .delete(remove_icon)
                .layer(axum::extract::DefaultBodyLimit::max(
                    uploads::upload_body_limit(state.max_avatar_bytes),
                )),
        )
        .with_state(state)
}

/// Detect a PNG, JPEG or WebP image from its magic bytes. Anything else
/// (including a GIF, or a text file renamed to `.png`) is `None`.
pub(crate) fn image_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// A generated storage name, `<kind>-<unix ms>-<uuid>`. The uploader's file
/// name never reaches the disk. The unix-ms part doubles as the `?v=` version
/// of the picture URL, so a changed picture is refetched by clients.
fn new_stored_name(kind: &str) -> String {
    format!("{kind}-{}-{}", now_ms(), Uuid::new_v4())
}

/// The `?v=` version encoded in a stored name (see [`new_stored_name`]).
fn version_of(stored_name: &str) -> i64 {
    stored_name
        .split('-')
        .nth(1)
        .and_then(|part| part.parse().ok())
        .unwrap_or(0)
}

/// The picture URL for a user, or `None` when they have no picture.
pub(crate) fn avatar_url(user_id: Uuid, stored_name: Option<&str>) -> Option<String> {
    stored_name.map(|name| format!("/api/users/{user_id}/avatar?v={}", version_of(name)))
}

/// The picture URL of a user, read from the database (for member rows built
/// outside a query that already selects the picture).
pub(crate) async fn avatar_url_of(state: &AppState, user_id: Uuid) -> Result<Option<String>> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT avatar_stored_name FROM users WHERE id = ?")
            .bind(user_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .flatten();
    Ok(avatar_url(user_id, stored.as_deref()))
}

/// The icon URL for a server, or `None` when it has no icon.
pub(crate) fn icon_url(server_id: Uuid, stored_name: Option<&str>) -> Option<String> {
    stored_name.map(|name| format!("/api/servers/{server_id}/icon?v={}", version_of(name)))
}

/// Read the `file` field of a picture upload and check it is a PNG, JPEG or
/// WebP image. Returns the bytes and the detected content type.
async fn read_picture(multipart: &mut Multipart, max: u64) -> Result<(Vec<u8>, &'static str)> {
    let mut stored: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(uploads::multipart_error)?
    {
        if field.name() == Some(FILE_FIELD) {
            stored = Some(uploads::read_limited(field, max).await?);
            break;
        }
    }
    let bytes = stored.ok_or_else(|| AppError::BadRequest("no file field in upload".into()))?;
    if bytes.is_empty() {
        return Err(AppError::BadRequest("uploaded picture is empty".into()));
    }
    let content_type = image_content_type(&bytes).ok_or_else(|| {
        AppError::BadRequest("the picture must be a PNG, JPEG or WebP image".into())
    })?;
    Ok((bytes, content_type))
}

/// Delete a replaced or removed picture file. Best effort: a file that is
/// already gone is not an error.
async fn remove_file(state: &AppState, stored_name: &str) {
    let _ = tokio::fs::remove_file(state.storage_dir.join(stored_name)).await;
}

/// Build the picture response with its stored content type.
fn picture_response(content_type: String, bytes: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CACHE_CONTROL, "private, no-cache".to_string()),
        ],
        Body::from(bytes),
    )
        .into_response()
}

/// Everyone who shares a server with `user_id`, including the user.
async fn users_sharing_a_server_with(state: &AppState, user_id: Uuid) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = sqlx::query(
        "SELECT DISTINCT m2.user_id
         FROM server_members m1
         JOIN server_members m2 ON m2.server_id = m1.server_id
         WHERE m1.user_id = ?",
    )
    .bind(user_id.to_string())
    .fetch_all(&state.db)
    .await
    .map(|rows| {
        rows.iter()
            .filter_map(|r| r.try_get::<String, _>("user_id").ok())
            .filter_map(|s| Uuid::parse_str(&s).ok())
            .collect()
    })
    .unwrap_or_default();
    ids.push(user_id);
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Tell everyone who can see the user's picture that it changed.
async fn announce_avatar(state: &AppState, user_id: Uuid, avatar_url: Option<String>) {
    let event = ServerEvent::UserAvatarUpdated {
        user_id,
        avatar_url,
    };
    for recipient in users_sharing_a_server_with(state, user_id).await {
        state.hub.send_to_user(recipient, event.clone()).await;
    }
}

/// `PUT /api/me/avatar`: set the signed-in user's own picture.
pub async fn upload_avatar(
    State(state): State<AppState>,
    user: AuthUser,
    mut multipart: Multipart,
) -> Result<StatusCode> {
    let (bytes, content_type) = read_picture(&mut multipart, state.max_avatar_bytes).await?;
    let stored_name = new_stored_name("avatar");
    uploads::write_storage(&state, &stored_name, &bytes)?;

    let previous: Option<String> =
        sqlx::query_scalar("SELECT avatar_stored_name FROM users WHERE id = ?")
            .bind(user.id.to_string())
            .fetch_optional(&state.db)
            .await?
            .flatten();
    sqlx::query("UPDATE users SET avatar_stored_name = ?, avatar_content_type = ? WHERE id = ?")
        .bind(&stored_name)
        .bind(content_type)
        .bind(user.id.to_string())
        .execute(&state.db)
        .await?;
    if let Some(previous) = previous {
        remove_file(&state, &previous).await;
    }

    announce_avatar(&state, user.id, avatar_url(user.id, Some(&stored_name))).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/me/avatar`: remove the signed-in user's picture; initials
/// come back for everyone.
pub async fn remove_avatar(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode> {
    let previous: Option<String> =
        sqlx::query_scalar("SELECT avatar_stored_name FROM users WHERE id = ?")
            .bind(user.id.to_string())
            .fetch_optional(&state.db)
            .await?
            .flatten();
    sqlx::query(
        "UPDATE users SET avatar_stored_name = NULL, avatar_content_type = NULL WHERE id = ?",
    )
    .bind(user.id.to_string())
    .execute(&state.db)
    .await?;
    if let Some(previous) = previous {
        remove_file(&state, &previous).await;
    }

    announce_avatar(&state, user.id, None).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/users/{user_id}/avatar`: a user's picture. Only the user and
/// members who share a server with them may see it; anyone else gets 404, as
/// does a user without a picture.
pub async fn get_user_avatar(
    State(state): State<AppState>,
    user: AuthUser,
    Path(user_id): Path<String>,
) -> Result<Response> {
    let target = parse_uuid(&user_id)?;
    if target != user.id && !crate::routes::share_a_server(&state, user.id, target).await? {
        return Err(AppError::NotFound);
    }
    let row = sqlx::query("SELECT avatar_stored_name, avatar_content_type FROM users WHERE id = ?")
        .bind(target.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let stored: Option<String> = row
        .try_get("avatar_stored_name")
        .map_err(AppError::Internal)?;
    let content_type: Option<String> = row
        .try_get("avatar_content_type")
        .map_err(AppError::Internal)?;
    let (Some(stored), Some(content_type)) = (stored, content_type) else {
        return Err(AppError::NotFound);
    };
    let bytes = uploads::read_storage(&state, &stored).await?;
    Ok(picture_response(content_type, bytes))
}

/// Refuse unless `user_id` is the owner of the server. Roles never grant the
/// server icon, not even `MANAGE_SERVER` or `ADMINISTRATOR`.
async fn require_owner(state: &AppState, user_id: Uuid, server_id: Uuid) -> Result<()> {
    let owner: Option<String> = sqlx::query_scalar("SELECT owner_id FROM servers WHERE id = ?")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    if owner.as_deref() == Some(user_id.to_string().as_str()) {
        Ok(())
    } else {
        Err(AppError::Forbidden)
    }
}

/// `PUT /api/servers/{id}/icon`: set a server's icon. Only the owner may;
/// roles do not grant it.
pub async fn upload_icon(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    require_owner(&state, user.id, server_id).await?;

    let (bytes, content_type) = read_picture(&mut multipart, state.max_avatar_bytes).await?;
    let stored_name = new_stored_name("icon");
    uploads::write_storage(&state, &stored_name, &bytes)?;

    let previous: Option<String> =
        sqlx::query_scalar("SELECT icon_stored_name FROM servers WHERE id = ?")
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .flatten();
    sqlx::query("UPDATE servers SET icon_stored_name = ?, icon_content_type = ? WHERE id = ?")
        .bind(&stored_name)
        .bind(content_type)
        .bind(server_id.to_string())
        .execute(&state.db)
        .await?;
    if let Some(previous) = previous {
        remove_file(&state, &previous).await;
    }

    announce_icon(&state, server_id, icon_url(server_id, Some(&stored_name))).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/servers/{id}/icon`: remove a server's icon (owner only).
pub async fn remove_icon(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    require_owner(&state, user.id, server_id).await?;

    let previous: Option<String> =
        sqlx::query_scalar("SELECT icon_stored_name FROM servers WHERE id = ?")
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .flatten();
    sqlx::query(
        "UPDATE servers SET icon_stored_name = NULL, icon_content_type = NULL WHERE id = ?",
    )
    .bind(server_id.to_string())
    .execute(&state.db)
    .await?;
    if let Some(previous) = previous {
        remove_file(&state, &previous).await;
    }

    announce_icon(&state, server_id, None).await;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/servers/{id}/icon`: a server's icon, for members of the server.
pub async fn get_server_icon(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Response> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let row = sqlx::query("SELECT icon_stored_name, icon_content_type FROM servers WHERE id = ?")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?
        .ok_or(AppError::NotFound)?;
    let stored: Option<String> = row
        .try_get("icon_stored_name")
        .map_err(AppError::Internal)?;
    let content_type: Option<String> = row
        .try_get("icon_content_type")
        .map_err(AppError::Internal)?;
    let (Some(stored), Some(content_type)) = (stored, content_type) else {
        return Err(AppError::NotFound);
    };
    let bytes = uploads::read_storage(&state, &stored).await?;
    Ok(picture_response(content_type, bytes))
}

/// Tell the members of a server that its icon changed.
async fn announce_icon(state: &AppState, server_id: Uuid, icon_url: Option<String>) {
    let members = permissions::member_ids(state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &members,
            ServerEvent::ServerIconUpdated {
                server_id,
                icon_url,
            },
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_png_jpeg_and_webp() {
        assert_eq!(
            image_content_type(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            image_content_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            image_content_type(b"RIFF\x00\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(image_content_type(b"GIF89a......"), None);
        assert_eq!(image_content_type(b"hello, this is text"), None);
        assert_eq!(image_content_type(b"RIFF\x00\x00\x00\x00WAVEfmt "), None);
        assert_eq!(image_content_type(b""), None);
    }

    #[test]
    fn version_comes_from_the_stored_name() {
        let name = "avatar-1700000000123-6f1c2a3b-0000-4000-8000-000000000000";
        assert_eq!(version_of(name), 1_700_000_000_123);
        assert_eq!(version_of("garbage"), 0);
    }
}
