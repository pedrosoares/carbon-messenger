//! File attachments (ticket #21).
//!
//! Files are stored self-hosted on the server's disk — there is no
//! third-party or Cloudflare storage. The flow is two-step so the message and
//! its files stay consistent:
//!
//! 1. `POST /api/servers/{id}/channels/{channel_id}/attachments` uploads one
//!    file (multipart/form-data, field `file`) and records it against the
//!    channel with no message yet. The uploader must be allowed to post in the
//!    channel.
//! 2. `SendMessageRequest.attachment_ids` links those uploads to the new
//!    message. [`link_attachments`] does the linking and returns the
//!    attachments so they ride along on the `MessageCreated` event.
//!
//! Downloads go through `GET /api/attachments/{id}`, which re-checks
//! [`crate::permissions::check`] for `ViewChannel` on the attachment's channel,
//! so only members who can see the message may download the file.

use axum::{
    body::Body,
    extract::multipart::{Field, Multipart},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use carbonis_protocol::Attachment;
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes::parse_uuid,
    state::AppState,
};

/// The multipart field name the client uploads the file under.
const FILE_FIELD: &str = "file";

/// Extra headroom, on top of [`AppState::max_upload_bytes`], allowed for the
/// multipart envelope (boundaries, headers) before axum's own body limit
/// rejects the request. Kept well above the per-file limit so the friendly
/// "file too large" error is the one the uploader sees.
const BODY_LIMIT_HEADROOM: usize = 1024 * 1024;

/// The axum body limit to apply to the upload route, derived from the
/// configured per-file limit.
pub fn upload_body_limit(max_upload_bytes: u64) -> usize {
    max_upload_bytes as usize + BODY_LIMIT_HEADROOM
}

/// `POST /api/servers/{server_id}/channels/{channel_id}/attachments`
///
/// Stores one uploaded file against the channel and returns its metadata. The
/// file is not attached to a message until a `SendMessageRequest` references
/// it through [`link_attachments`].
pub async fn upload_attachment(
    axum::extract::State(state): axum::extract::State<AppState>,
    user: AuthUser,
    axum::extract::Path((server_id, channel_id)): axum::extract::Path<(String, String)>,
    mut multipart: Multipart,
) -> Result<Json<Attachment>> {
    let server_id = parse_uuid(&server_id)?;
    let channel_id = parse_uuid(&channel_id)?;

    // Uploading is a posting action: only members who may post in the channel
    // (and are not timed out) may attach files to it.
    let kind = channel_kind(&state, server_id, channel_id).await?;
    // Announcement channels need `PostAnnouncement`; mirrors `send_message`.
    let action = match kind.as_deref() {
        Some("announcement") => Action::PostAnnouncement,
        _ => Action::PostMessage,
    };
    permissions::check(&state, user.id, action, server_id, Some(channel_id)).await?;
    // A forum channel takes no chat messages, so there is nothing a file
    // uploaded there could ever be attached to.
    if kind.as_deref() == Some("forum") {
        return Err(AppError::BadRequest(
            "files cannot be uploaded to a forum channel".into(),
        ));
    }
    permissions::require_not_timed_out(&state, user.id, server_id).await?;
    // Nor may a member below the server's verification level (ticket #31), who
    // could not send the message either.
    crate::verification::check_can_post(&state, server_id, user.id).await?;

    // Read the first `file` field, enforcing the configured size limit as the
    // bytes stream in so an oversized upload is rejected without being fully
    // buffered.
    let mut stored: Option<(String, String, Vec<u8>)> = None;
    while let Some(field) = multipart.next_field().await.map_err(multipart_error)? {
        if field.name() == Some(FILE_FIELD) {
            let filename = clean_filename(field.file_name().unwrap_or("file"));
            let content_type = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_string();
            let bytes = read_limited(field, state.max_upload_bytes).await?;
            stored = Some((filename, content_type, bytes));
            break;
        }
    }
    let (filename, content_type, bytes) =
        stored.ok_or_else(|| AppError::BadRequest("no file field in upload".into()))?;
    if bytes.is_empty() {
        return Err(AppError::BadRequest("uploaded file is empty".into()));
    }

    // Store the bytes under a generated name (the attachment id) so the
    // uploader-chosen filename never touches the filesystem.
    let id = Uuid::new_v4();
    let stored_name = id.to_string();
    write_storage(&state, &stored_name, &bytes)?;

    let now = now_ms();
    sqlx::query(
        "INSERT INTO attachments (id, message_id, channel_id, uploader_id, filename, content_type, size, stored_name, created_at)
         VALUES (?, NULL, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(channel_id.to_string())
    .bind(user.id.to_string())
    .bind(&filename)
    .bind(&content_type)
    .bind(bytes.len() as i64)
    .bind(&stored_name)
    .bind(now)
    .execute(&state.db)
    .await?;

    Ok(Json(Attachment {
        id,
        message_id: None,
        filename,
        content_type,
        size: bytes.len() as i64,
        created_at: now,
    }))
}

/// `GET /api/attachments/{id}`
///
/// Streams a stored file back. The caller must be able to view the channel the
/// attachment belongs to — the same membership check that gates the message it
/// is attached to — so a file address alone is not enough to read it.
pub async fn download_attachment(
    axum::extract::State(state): axum::extract::State<AppState>,
    user: AuthUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Response> {
    let attachment_id = parse_uuid(&id)?;
    let row = sqlx::query(
        "SELECT a.filename, a.content_type, a.stored_name, c.server_id, c.id AS channel_id
         FROM attachments a
         JOIN channels c ON c.id = a.channel_id
         WHERE a.id = ?",
    )
    .bind(attachment_id.to_string())
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Err(AppError::NotFound);
    };
    let server_id = parse_uuid(&row.get::<String, _>("server_id"))?;
    let channel_id = parse_uuid(&row.get::<String, _>("channel_id"))?;

    // Only members who can view the channel (and therefore the message the
    // file is attached to) may download it.
    permissions::check(
        &state,
        user.id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;

    let stored_name: String = row.get("stored_name");
    let filename: String = row.get("filename");
    let content_type: String = row.get("content_type");
    let bytes = read_storage(&state, &stored_name).await?;

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, content_disposition(&filename)),
        ],
        Body::from(bytes),
    )
        .into_response())
}

/// Link the given uploaded attachments to a newly created message.
///
/// Runs inside the caller's transaction, together with the message insert, so
/// a rejected send leaves nothing behind: if any id is invalid the transaction
/// is rolled back and neither the message nor any partial linking survives.
///
/// Every id must exist, belong to `channel_id`, have been uploaded by
/// `uploader_id` (the sender), and be unattached; otherwise the whole send is
/// rejected. Returns the attachments in the order given so they can be
/// embedded in the [`carbonis_protocol::Message`].
pub(crate) async fn link_attachments(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    channel_id: Uuid,
    message_id: i64,
    uploader_id: Uuid,
    attachment_ids: &[Uuid],
) -> Result<Vec<Attachment>> {
    let mut attachments = Vec::with_capacity(attachment_ids.len());
    for &id in attachment_ids {
        let row = sqlx::query(
            "SELECT filename, content_type, size, created_at
             FROM attachments
             WHERE id = ? AND channel_id = ? AND message_id IS NULL AND uploader_id = ?",
        )
        .bind(id.to_string())
        .bind(channel_id.to_string())
        .bind(uploader_id.to_string())
        .fetch_optional(&mut **tx)
        .await?;
        let Some(row) = row else {
            return Err(AppError::BadRequest(format!(
                "attachment {id} was not found in this channel, is already attached, or was not uploaded by you"
            )));
        };
        sqlx::query("UPDATE attachments SET message_id = ? WHERE id = ?")
            .bind(message_id)
            .bind(id.to_string())
            .execute(&mut **tx)
            .await?;
        attachments.push(Attachment {
            id,
            message_id: Some(message_id),
            filename: row.get("filename"),
            content_type: row.get("content_type"),
            size: row.get("size"),
            created_at: row.get("created_at"),
        });
    }
    Ok(attachments)
}

/// Load the attachments for a set of messages in one query, grouped by
/// message id. Used when returning message history so each message carries its
/// files.
pub(crate) async fn attachments_for_messages(
    state: &AppState,
    message_ids: &[i64],
) -> Result<std::collections::HashMap<i64, Vec<Attachment>>> {
    let mut by_message: std::collections::HashMap<i64, Vec<Attachment>> =
        std::collections::HashMap::new();
    if message_ids.is_empty() {
        return Ok(by_message);
    }
    // Build an `IN (…)` list of placeholders for the message ids.
    let placeholders = vec!["?"; message_ids.len()].join(", ");
    let sql = format!(
        "SELECT id, message_id, filename, content_type, size, created_at
         FROM attachments
         WHERE message_id IN ({placeholders})
         ORDER BY created_at ASC, id ASC"
    );
    let mut query = sqlx::query(&sql);
    for id in message_ids {
        query = query.bind(*id);
    }
    let rows = query.fetch_all(&state.db).await?;
    for row in rows {
        let message_id: i64 = row.get("message_id");
        by_message.entry(message_id).or_default().push(Attachment {
            id: crate::routes::uuid_of(&row, "id")?,
            message_id: Some(message_id),
            filename: row.get("filename"),
            content_type: row.get("content_type"),
            size: row.get("size"),
            created_at: row.get("created_at"),
        });
    }
    Ok(by_message)
}

/// The stored kind of the server's channel, or `None` when there is no such
/// channel (the permission check then refuses it).
async fn channel_kind(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT kind FROM channels WHERE id = ? AND server_id = ?")
            .bind(channel_id.to_string())
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?,
    )
}

/// Read a multipart field up to `max` bytes, rejecting anything larger as it
/// streams so an oversized upload is never fully buffered.
pub(crate) async fn read_limited(mut field: Field<'_>, max: u64) -> Result<Vec<u8>> {
    let mut data: Vec<u8> = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        data.extend_from_slice(&chunk);
        if data.len() as u64 > max {
            return Err(AppError::PayloadTooLarge(format!(
                "file exceeds the {max}-byte limit"
            )));
        }
    }
    Ok(data)
}

/// Map a multipart parsing error onto our error type, preserving the status
/// axum/multer chose (e.g. 413 for an over-limit body).
pub(crate) fn multipart_error(e: axum::extract::multipart::MultipartError) -> AppError {
    let status = e.status();
    let text = e.body_text();
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        AppError::PayloadTooLarge(text)
    } else {
        AppError::BadRequest(text)
    }
}

/// Reduce an uploader-chosen file name to something safe to display and to put
/// in a `Content-Disposition` header: only the final path component, no
/// control characters, quotes or separators, capped in length.
fn clean_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\' && *c != '/')
        .take(200)
        .collect();
    if cleaned.trim().is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

/// A `Content-Disposition` value that forces a download with a sanitized file
/// name.
///
/// The plain `filename` parameter must stay ASCII (header values are), so any
/// non-ASCII or special character becomes `_`. The real name rides along in
/// the RFC 5987 `filename*` parameter, percent-encoded as UTF-8, which modern
/// clients prefer when present.
fn content_disposition(filename: &str) -> String {
    // ASCII fallback: keep printable ASCII except the characters that would
    // break out of the quoted string; everything else becomes `_`.
    let ascii: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_control() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ascii = if ascii.trim().is_empty() {
        "file".to_string()
    } else {
        ascii
    };
    // RFC 5987 ext-value: percent-encode every byte outside the unreserved
    // set (letters, digits, `-`, `.`, `_`, `~`).
    let encoded: String = filename
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Write `bytes` to `storage_dir/stored_name`, creating the directory if needed.
pub(crate) fn write_storage(state: &AppState, stored_name: &str, bytes: &[u8]) -> Result<()> {
    std::fs::create_dir_all(&state.storage_dir)
        .map_err(|e| AppError::Internal(sqlx::Error::Io(e)))?;
    std::fs::write(state.storage_dir.join(stored_name), bytes)
        .map_err(|e| AppError::Internal(sqlx::Error::Io(e)))
}

/// Read a stored file, mapping a missing file to 404.
pub(crate) async fn read_storage(state: &AppState, stored_name: &str) -> Result<Vec<u8>> {
    tokio::fs::read(state.storage_dir.join(stored_name))
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AppError::NotFound
            } else {
                AppError::Internal(sqlx::Error::Io(e))
            }
        })
}
