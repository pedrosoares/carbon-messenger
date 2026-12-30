//! Full-text message search (ticket #6).
//!
//! The FTS5 index lives in migration `20250101000016_search.sql` and is kept in sync
//! by database triggers, so edits and deletes never leave stale entries.
//! Forum post titles have their own index (migration
//! `20250101000030_forum_post_search.sql`, ticket #62).
//!
//! Two rules matter here:
//!
//! - **Query safety.** The user's text is never handed to FTS5 as a raw
//!   expression. Every word is turned into a quoted phrase (with internal
//!   quotes doubled), so quotes and operators (`AND`, `OR`, `NEAR`, `*`,
//!   `-`, `:`, `^`) are searched for literally and can neither break the
//!   query nor change its meaning.
//! - **Permissions.** Every hit is filtered through
//!   [`crate::permissions::check`] before it leaves the server: a message in
//!   a channel the user cannot view, or in a conversation they are not part
//!   of, never appears — including after access is removed, because the check
//!   runs on every search.

use std::collections::HashSet;

use carbonis_protocol::{SearchHit, SearchPlace};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    error::{AppError, Result},
    permissions::{self, Action},
    state::AppState,
};

/// Turn user input into a safe FTS5 match expression.
///
/// Each run of non-whitespace characters becomes one quoted phrase; quotes
/// inside are doubled. Phrases are joined with spaces, which FTS5 reads as
/// an implicit AND: a message must contain every word.
pub fn build_match(query: &str) -> String {
    query
        .split_whitespace()
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Search messages the user may see for `query`, newest relevance first.
///
/// `limit` is clamped to 1..=100. An empty query returns no hits.
pub async fn search(
    state: &AppState,
    user_id: Uuid,
    query: &str,
    limit: i64,
) -> Result<Vec<SearchHit>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let expression = build_match(query);
    let limit = limit.clamp(1, 100);
    // Fetch a few extra candidates per source: permission filtering happens
    // after the query, so a few hidden hits must not crowd out visible ones.
    let candidates = limit * 3;

    let mut hits: Vec<SearchHit> = Vec::new();
    // Forum posts already listed: one card per post, however many of its
    // parts (title, text, replies) match.
    let mut seen_posts: HashSet<Uuid> = HashSet::new();

    // Channel messages (threads are messages in a channel, so they are
    // covered by the same index). A message carrying a `post_id` is part of
    // a forum post: it is reported as that post, not as a channel message.
    let rows = sqlx::query(
        "SELECT m.id, m.channel_id, m.author_id, m.content, m.created_at,
                m.post_id, fp.title AS post_title,
                u.username AS author_name,
                s.id AS server_id, s.name AS server_name,
                c.name AS channel_name
         FROM messages_fts f
         JOIN messages m ON m.id = f.rowid
         JOIN channels c ON c.id = m.channel_id
         JOIN servers s ON s.id = c.server_id
         JOIN users u ON u.id = m.author_id
         LEFT JOIN forum_posts fp ON fp.id = m.post_id
         WHERE messages_fts MATCH ?
         ORDER BY rank
         LIMIT ?",
    )
    .bind(&expression)
    .bind(candidates)
    .fetch_all(&state.db)
    .await?;
    for row in &rows {
        if hits.len() as i64 >= limit {
            break;
        }
        let server_id = match uuid_of(row, "server_id") {
            Ok(id) => id,
            Err(_) => continue,
        };
        let channel_id = match uuid_of(row, "channel_id") {
            Ok(id) => id,
            Err(_) => continue,
        };
        // Permission filter: the user must be able to view this channel.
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
            continue;
        }
        let post_id: Option<String> = row.try_get("post_id").map_err(AppError::Internal)?;
        let place = match post_id {
            Some(post_id) => {
                let post_id = match Uuid::parse_str(&post_id) {
                    Ok(id) => id,
                    Err(_) => continue,
                };
                if !seen_posts.insert(post_id) {
                    continue;
                }
                SearchPlace::Post {
                    server_id,
                    server_name: row.try_get("server_name").map_err(AppError::Internal)?,
                    channel_id,
                    channel_name: row.try_get("channel_name").map_err(AppError::Internal)?,
                    post_id,
                    post_title: row.try_get("post_title").map_err(AppError::Internal)?,
                }
            }
            None => SearchPlace::Channel {
                server_id,
                server_name: row.try_get("server_name").map_err(AppError::Internal)?,
                channel_id,
                channel_name: row.try_get("channel_name").map_err(AppError::Internal)?,
            },
        };
        hits.push(SearchHit {
            id: row.try_get("id").map_err(AppError::Internal)?,
            author_id: uuid_of(row, "author_id")?,
            author_name: row.try_get("author_name").map_err(AppError::Internal)?,
            content: row.try_get("content").map_err(AppError::Internal)?,
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
            place,
        });
    }

    // Forum post titles (ticket #62). The hit shows the post's opening text
    // and opens the post; the same permission filter applies to its channel.
    let rows = sqlx::query(
        "SELECT om.id, om.content, p.id AS post_id, p.title AS post_title,
                p.channel_id, p.author_id, p.created_at,
                u.username AS author_name,
                s.id AS server_id, s.name AS server_name,
                c.name AS channel_name
         FROM forum_post_titles_fts f
         JOIN forum_posts p ON p.id = f.post_id
         JOIN messages om ON om.id = (SELECT MIN(id) FROM messages WHERE post_id = p.id)
         JOIN channels c ON c.id = p.channel_id
         JOIN servers s ON s.id = c.server_id
         JOIN users u ON u.id = p.author_id
         WHERE forum_post_titles_fts MATCH ?
         ORDER BY rank
         LIMIT ?",
    )
    .bind(&expression)
    .bind(candidates)
    .fetch_all(&state.db)
    .await?;
    for row in &rows {
        if hits.len() as i64 >= limit {
            break;
        }
        let server_id = match uuid_of(row, "server_id") {
            Ok(id) => id,
            Err(_) => continue,
        };
        let channel_id = match uuid_of(row, "channel_id") {
            Ok(id) => id,
            Err(_) => continue,
        };
        let post_id = match uuid_of(row, "post_id") {
            Ok(id) => id,
            Err(_) => continue,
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
            continue;
        }
        if !seen_posts.insert(post_id) {
            continue;
        }
        hits.push(SearchHit {
            id: row.try_get("id").map_err(AppError::Internal)?,
            author_id: uuid_of(row, "author_id")?,
            author_name: row.try_get("author_name").map_err(AppError::Internal)?,
            content: row.try_get("content").map_err(AppError::Internal)?,
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
            place: SearchPlace::Post {
                server_id,
                server_name: row.try_get("server_name").map_err(AppError::Internal)?,
                channel_id,
                channel_name: row.try_get("channel_name").map_err(AppError::Internal)?,
                post_id,
                post_title: row.try_get("post_title").map_err(AppError::Internal)?,
            },
        });
    }

    // DM messages: only conversations the user belongs to. The join on
    // `conversation_members` is the permission check — a conversation the
    // user is not part of yields no rows at all.
    let rows = sqlx::query(
        "SELECT m.id, m.conversation_id, m.sender_id, m.content, m.created_at,
                u.username AS author_name,
                (SELECT username FROM users
                  WHERE id = (SELECT user_id FROM conversation_members
                              WHERE conversation_id = m.conversation_id AND user_id <> ?
                              LIMIT 1)) AS other_name
         FROM dm_messages_fts f
         JOIN dm_messages m ON m.id = f.rowid
         JOIN conversation_members me
           ON me.conversation_id = m.conversation_id AND me.user_id = ?
         JOIN users u ON u.id = m.sender_id
         WHERE dm_messages_fts MATCH ?
         ORDER BY rank
         LIMIT ?",
    )
    .bind(user_id.to_string())
    .bind(user_id.to_string())
    .bind(&expression)
    .bind(candidates)
    .fetch_all(&state.db)
    .await?;
    for row in &rows {
        if hits.len() as i64 >= limit {
            break;
        }
        hits.push(SearchHit {
            id: row.try_get("id").map_err(AppError::Internal)?,
            author_id: uuid_of(row, "sender_id")?,
            author_name: row.try_get("author_name").map_err(AppError::Internal)?,
            content: row.try_get("content").map_err(AppError::Internal)?,
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
            place: SearchPlace::Dm {
                conversation_id: uuid_of(row, "conversation_id")?,
                with_username: row
                    .try_get::<Option<String>, _>("other_name")
                    .map_err(AppError::Internal)?
                    .unwrap_or_default(),
            },
        });
    }

    Ok(hits)
}

fn uuid_of(row: &sqlx::sqlite::SqliteRow, column: &str) -> Result<Uuid> {
    let s: String = row.try_get(column).map_err(AppError::Internal)?;
    Uuid::parse_str(&s)
        .map_err(|_| AppError::Internal(sqlx::Error::Protocol(format!("bad uuid in {column}"))))
}
