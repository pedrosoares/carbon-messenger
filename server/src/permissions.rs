//! The one place permissions are decided.
//!
//! Every route and every live event goes through [`check`]. Today the rule is
//! "membership is enough"; role and channel overrides will slot in here later
//! without touching handlers.

use sqlx::Row;
use uuid::Uuid;

use crate::{
    error::{AppError, Result},
    state::AppState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// See a server's metadata, channel list and member list.
    ViewServer,
    /// Read a channel's history.
    ViewChannel,
    /// Post a message in a channel.
    PostMessage,
    /// Create a channel in a server.
    CreateChannel,
    /// Create invites for a server.
    Invite,
    /// Settings that only the owner may change. Reserved for the role/override
    /// ticket; not enforced yet.
    #[allow(dead_code)]
    ManageServer,
}

/// Check whether `user_id` may perform `action` on the given server (and
/// optionally channel). Returns `Ok(())` or `Err(Forbidden)`.
pub async fn check(
    state: &AppState,
    user_id: Uuid,
    action: Action,
    server_id: Uuid,
    channel_id: Option<Uuid>,
) -> Result<()> {
    // Channel-scoped actions first require the channel to exist in the server.
    if let Some(channel_id) = channel_id {
        let channel = sqlx::query("SELECT id FROM channels WHERE id = ? AND server_id = ?")
            .bind(channel_id.to_string())
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?;
        if channel.is_none() {
            return Err(AppError::NotFound);
        }
    }

    let member = sqlx::query("SELECT 1 FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(&state.db)
        .await?;

    match (member.is_some(), action) {
        // Membership is enough for everything in this ticket.
        (true, _) => Ok(()),
        (false, _) => Err(AppError::Forbidden),
    }
}

/// All member ids of a server (for live fan-out).
pub async fn member_ids(state: &AppState, server_id: Uuid) -> Vec<Uuid> {
    sqlx::query("SELECT user_id FROM server_members WHERE server_id = ?")
        .bind(server_id.to_string())
        .fetch_all(&state.db)
        .await
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.try_get::<String, _>("user_id").ok())
                .filter_map(|s| Uuid::parse_str(&s).ok())
                .collect()
        })
        .unwrap_or_default()
}
