//! The one place permissions are decided.
//!
//! Every route and every live event goes through [`check`]. A user's
//! effective permissions are the union of the permissions of all their roles
//! (the `@everyone` role always applies); the server owner implicitly holds
//! everything.
//!
//! On top of that, a channel may override the channel-level permissions of
//! individual roles ([`channel_permissions`]): an explicit *allow* or *deny*
//! on that channel wins over the role's server-wide permission, and anything
//! left on *inherit* keeps the server-wide value. Overrides apply in that one
//! channel only, and [`check`] applies them for every channel-scoped action,
//! so HTTP routes and live fan-out cannot drift apart.
//!
//! Override precedence (ticket #44), in this order:
//!
//! 1. The `@everyone` override for the channel applies first, on top of the
//!    server-wide permissions.
//! 2. The member's other roles then apply together: their denies are applied,
//!    then their allows, so an allow wins among them.
//!
//! So "deny View Channel to @everyone, allow it to Moderators" hides the
//! channel from everyone except the Moderators: a role's allow beats the
//! `@everyone` deny, while a role's deny still beats an `@everyone` allow.
//!
//! Role management adds two more rules on top:
//!
//! - a member may only manage roles strictly **below** their highest role
//!   (the owner may manage any role), and
//! - a member may only grant permissions they hold themselves.

use carbonis_protocol::{
    ChannelOverride, OverrideState, Permissions, Role, ServerEvent, CHANNEL_PERMISSION_BITS,
};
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
    /// Settings that only the owner may change.
    ManageServer,
    /// Create, edit, reorder and delete roles, and assign roles to members.
    ManageRoles,
    /// Time members out (moderation).
    TimeoutMembers,
    /// Create, edit and cancel the server's scheduled events.
    ManageEvents,
    /// Create, view and revoke a channel's incoming webhooks.
    ManageWebhooks,
    /// Post in an announcement channel. Announcement channels are read by
    /// everyone with access, but only roles holding this permission post.
    PostAnnouncement,
    /// Create, edit and delete the server's AutoMod message filters.
    ManageAutoMod,
    /// View the server's audit log of moderation actions.
    ViewAuditLog,
    /// Connect to a voice channel.
    Connect,
    /// Speak in a voice channel (publish audio).
    Speak,
    /// Share webcam video in a voice channel (publish video).
    Video,
    /// Manage a stage channel: invite speakers, move them back to the
    /// audience, and start or end the stage with a topic (ticket #11).
    ManageStage,
    /// Share a screen or game into a voice channel (streaming).
    Stream,
    /// Add and delete a forum channel's tags (ticket #60).
    ManageChannels,
}

impl Action {
    /// The permission bit that authorizes this action.
    fn permission(self) -> Permissions {
        match self {
            Action::ViewServer => Permissions::VIEW_SERVER,
            Action::ViewChannel => Permissions::VIEW_CHANNEL,
            Action::PostMessage => Permissions::POST_MESSAGE,
            Action::CreateChannel => Permissions::CREATE_CHANNEL,
            Action::Invite => Permissions::CREATE_INVITE,
            Action::ManageServer => Permissions::MANAGE_SERVER,
            Action::ManageRoles => Permissions::MANAGE_ROLES,
            Action::TimeoutMembers => Permissions::TIMEOUT_MEMBERS,
            Action::ManageEvents => Permissions::MANAGE_EVENTS,
            Action::ManageWebhooks => Permissions::MANAGE_WEBHOOKS,
            Action::PostAnnouncement => Permissions::POST_ANNOUNCEMENTS,
            Action::ManageAutoMod => Permissions::MANAGE_AUTOMOD,
            Action::ViewAuditLog => Permissions::VIEW_AUDIT_LOG,
            Action::Connect => Permissions::CONNECT,
            Action::Speak => Permissions::SPEAK,
            Action::Video => Permissions::VIDEO,
            Action::ManageStage => Permissions::MANAGE_STAGE,
            Action::Stream => Permissions::STREAM,
            Action::ManageChannels => Permissions::MANAGE_CHANNELS,
        }
    }
}

/// What a user holds on one server: whether they own it, their effective
/// server-wide permissions and the position of their highest role.
#[derive(Clone, Copy, Debug)]
pub struct RoleContext {
    pub user_id: Uuid,
    /// The server this context was built for.
    pub server_id: Uuid,
    pub is_owner: bool,
    /// Union of the permissions of all the user's roles (including
    /// `@everyone`). The owner holds [`Permissions::ADMINISTRATOR`].
    pub permissions: Permissions,
    /// Position of the user's highest role. [`i64::MAX`] for the owner.
    pub highest_position: i64,
}

/// Build the [`RoleContext`] for `user_id` on `server_id`, or `None` if the
/// user is not a member (and not the owner).
pub async fn role_context(
    state: &AppState,
    user_id: Uuid,
    server_id: Uuid,
) -> Result<Option<RoleContext>> {
    let server = sqlx::query("SELECT owner_id FROM servers WHERE id = ?")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    let Some(server) = server else {
        return Ok(None);
    };
    let owner_id: String = server.try_get("owner_id").unwrap_or_default();
    if owner_id == user_id.to_string() {
        return Ok(Some(RoleContext {
            user_id,
            server_id,
            is_owner: true,
            permissions: Permissions::ADMINISTRATOR,
            highest_position: i64::MAX,
        }));
    }

    // Only members have any permissions on this server.
    let member = sqlx::query("SELECT 1 FROM server_members WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(user_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    if member.is_none() {
        return Ok(None);
    }

    // Every role that applies to the user: the managed `@everyone` role plus
    // the roles assigned to them.
    let rows = sqlx::query(
        "SELECT r.id, r.server_id, r.name, r.position, r.permissions, r.managed, r.created_at
         FROM roles r
         LEFT JOIN member_roles mr
           ON mr.role_id = r.id AND mr.server_id = r.server_id AND mr.user_id = ?
         WHERE r.server_id = ? AND (r.managed = 1 OR mr.role_id IS NOT NULL)",
    )
    .bind(user_id.to_string())
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;

    if rows.is_empty() {
        return Ok(None);
    }

    let mut permissions = Permissions::default();
    let mut highest_position = i64::MIN;
    for row in &rows {
        permissions = permissions.union(role_permissions(row));
        let position: i64 = row.try_get("position").unwrap_or(0);
        highest_position = highest_position.max(position);
    }

    Ok(Some(RoleContext {
        user_id,
        server_id,
        is_owner: false,
        permissions,
        highest_position,
    }))
}

/// True when `permissions` carries a management or moderation bit.
///
/// Onboarding may only grant roles without such permissions, so answering
/// questions can never hand out power over the server (ticket #32).
pub fn is_privileged(permissions: Permissions) -> bool {
    const PRIVILEGED: u64 = Permissions::ADMINISTRATOR.0
        | Permissions::MANAGE_SERVER.0
        | Permissions::MANAGE_ROLES.0
        | Permissions::KICK_MEMBERS.0
        | Permissions::BAN_MEMBERS.0
        | Permissions::TIMEOUT_MEMBERS.0
        | Permissions::MANAGE_EVENTS.0
        | Permissions::MANAGE_WEBHOOKS.0
        | Permissions::MANAGE_AUTOMOD.0
        | Permissions::MANAGE_CHANNELS.0;
    (permissions.0 & PRIVILEGED) != 0
}

/// Check whether `user_id` may perform `action` on the given server (and
/// optionally channel). Returns `Ok(())` or `Err(Forbidden)`.
///
/// This is the single server-side permission check: HTTP routes call it, and
/// live-event fan-out and (later) media go through the same [`role_context`].
/// For a channel-scoped action the channel's per-role overrides are applied on
/// top of the server-wide permissions, so an override takes effect for the
/// member immediately, without reconnecting.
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

    match role_context(state, user_id, server_id).await? {
        // The owner holds every permission.
        Some(ctx) if ctx.is_owner => Ok(()),
        Some(ctx) => {
            let permissions = match channel_id {
                Some(channel_id) => channel_permissions(state, &ctx, channel_id).await?,
                None => ctx.permissions,
            };
            // A channel-scoped action also requires View Channel (ticket
            // #44): a member who cannot see the channel cannot read, post,
            // react or connect there, whatever the action's own bit says.
            if channel_id.is_some() && !permissions.implies(Permissions::VIEW_CHANNEL) {
                return Err(AppError::Forbidden);
            }
            if permissions.implies(action.permission()) {
                Ok(())
            } else {
                Err(AppError::Forbidden)
            }
        }
        // Not a member.
        None => Err(AppError::Forbidden),
    }
}

/// The roles whose overrides apply to `user_id` on `server_id`: the managed
/// `@everyone` role plus the roles assigned to the member.
pub async fn applicable_role_ids(state: &AppState, server_id: Uuid, user_id: Uuid) -> Vec<Uuid> {
    sqlx::query(
        "SELECT r.id FROM roles r
         LEFT JOIN member_roles mr
           ON mr.role_id = r.id AND mr.server_id = r.server_id AND mr.user_id = ?
         WHERE r.server_id = ? AND (r.managed = 1 OR mr.role_id IS NOT NULL)",
    )
    .bind(user_id.to_string())
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await
    .map(|rows| uuid_column(&rows, "id"))
    .unwrap_or_default()
}

/// Every override stored on one channel.
pub async fn channel_overrides(state: &AppState, channel_id: Uuid) -> Result<Vec<ChannelOverride>> {
    let rows =
        sqlx::query("SELECT role_id, allow, deny FROM channel_role_overrides WHERE channel_id = ?")
            .bind(channel_id.to_string())
            .fetch_all(&state.db)
            .await?;

    let mut out = Vec::with_capacity(rows.len() * CHANNEL_PERMISSION_BITS.len());
    for row in &rows {
        let Some(role_id) = row
            .try_get::<String, _>("role_id")
            .ok()
            .and_then(|s| Uuid::parse_str(&s).ok())
        else {
            continue;
        };
        let allow = Permissions(row.try_get::<i64, _>("allow").unwrap_or(0) as u64);
        let deny = Permissions(row.try_get::<i64, _>("deny").unwrap_or(0) as u64);
        for &(bit, _) in CHANNEL_PERMISSION_BITS {
            if deny.contains(bit) {
                out.push(ChannelOverride {
                    role_id,
                    permission: bit,
                    state: OverrideState::Deny,
                });
            } else if allow.contains(bit) {
                out.push(ChannelOverride {
                    role_id,
                    permission: bit,
                    state: OverrideState::Allow,
                });
            }
        }
    }
    Ok(out)
}

/// The permissions `ctx` holds in `channel_id`: the server-wide permissions
/// with the channel's overrides for the roles that apply to the member applied
/// on top.
///
/// The `@everyone` override applies first, then the member's other roles
/// together (their denies, then their allows, so an allow wins among them);
/// a bit neither side mentions keeps the server-wide value. The owner holds
/// everything and overrides do not apply to them.
pub async fn channel_permissions(
    state: &AppState,
    ctx: &RoleContext,
    channel_id: Uuid,
) -> Result<Permissions> {
    if ctx.is_owner {
        return Ok(Permissions::ADMINISTRATOR);
    }
    let role_ids = applicable_role_ids(state, ctx_server(ctx), ctx.user_id).await;
    let everyone = everyone_role_id(state, ctx_server(ctx)).await;
    Ok(apply_overrides(
        ctx.permissions,
        &channel_overrides(state, channel_id).await?,
        &role_ids,
        everyone,
    ))
}

/// The id of a server's `@everyone` role (the managed one), if it exists.
/// Its overrides apply first, before the member's other roles (ticket #44).
pub async fn everyone_role_id(state: &AppState, server_id: Uuid) -> Option<Uuid> {
    sqlx::query_scalar::<_, String>("SELECT id FROM roles WHERE server_id = ? AND managed = 1")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .and_then(|s| Uuid::parse_str(&s).ok())
}

/// The server a [`RoleContext`] belongs to. Kept on the context by the caller
/// because [`RoleContext`] is copied around by value.
fn ctx_server(ctx: &RoleContext) -> Uuid {
    ctx.server_id
}

/// Apply a channel's overrides to a member's server-wide permissions.
///
/// `role_ids` are the roles whose overrides count for this member, and
/// `everyone` is the id of the member's `@everyone` role (the managed one),
/// if the server has one. Precedence (ticket #44), in this order:
///
/// 1. The `@everyone` override applies first, on top of the server-wide
///    value.
/// 2. The member's other roles then apply together: their denies are applied,
///    then their allows, so an allow wins among them.
///
/// So "deny View Channel to @everyone, allow it to Moderators" hides the
/// channel from everyone except the Moderators, while a role's deny still
/// beats an `@everyone` allow. A bit neither side mentions keeps the value
/// from the previous step.
pub fn apply_overrides(
    base: Permissions,
    overrides: &[ChannelOverride],
    role_ids: &[Uuid],
    everyone: Option<Uuid>,
) -> Permissions {
    let mut bits = base.0;
    for &(bit, _) in CHANNEL_PERMISSION_BITS {
        // 1. The @everyone override applies first.
        if let Some(everyone) = everyone {
            for override_ in overrides {
                if override_.role_id == everyone && override_.permission.contains(bit) {
                    match override_.state {
                        OverrideState::Allow => bits |= bit.0,
                        OverrideState::Deny => bits &= !bit.0,
                        OverrideState::Inherit => {}
                    }
                }
            }
        }
        // 2. The member's other roles apply together: denies first, then
        // allows, so an allow wins among them.
        let mut allow = false;
        let mut deny = false;
        for override_ in overrides {
            if Some(override_.role_id) == everyone
                || !role_ids.contains(&override_.role_id)
                || !override_.permission.contains(bit)
            {
                continue;
            }
            match override_.state {
                OverrideState::Allow => allow = true,
                OverrideState::Deny => deny = true,
                OverrideState::Inherit => {}
            }
        }
        if deny {
            bits &= !bit.0;
        } else if allow {
            bits |= bit.0;
        }
    }
    Permissions(bits)
}

/// The members of `server_id` who hold `action` in `channel_id`, for live
/// fan-out. The owner is always included.
///
/// This is [`check`] for a whole server at once: the roles, assignments and
/// overrides are loaded in a handful of queries instead of one per member, so
/// a message still reaches everyone quickly.
pub async fn members_with_permission(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    action: Action,
) -> Vec<Uuid> {
    let owner: Option<Uuid> = sqlx::query("SELECT owner_id FROM servers WHERE id = ?")
        .bind(server_id.to_string())
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .and_then(|row| Uuid::parse_str(&row.try_get::<String, _>("owner_id").ok()?).ok());

    let roles: Vec<(Uuid, Permissions, bool)> =
        sqlx::query("SELECT id, permissions, managed FROM roles WHERE server_id = ?")
            .bind(server_id.to_string())
            .fetch_all(&state.db)
            .await
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let id = Uuid::parse_str(&row.try_get::<String, _>("id").ok()?).ok()?;
                        let permissions =
                            Permissions(row.try_get::<i64, _>("permissions").unwrap_or(0) as u64);
                        let managed = row.try_get::<i64, _>("managed").unwrap_or(0) != 0;
                        Some((id, permissions, managed))
                    })
                    .collect()
            })
            .unwrap_or_default();

    // A failed lookup must not drop a deny, so it delivers to nobody.
    let Ok(assignment_rows) =
        sqlx::query("SELECT user_id, role_id FROM member_roles WHERE server_id = ?")
            .bind(server_id.to_string())
            .fetch_all(&state.db)
            .await
    else {
        return Vec::new();
    };
    let assignments: Vec<(Uuid, Uuid)> = assignment_rows
        .iter()
        .filter_map(|row| {
            let user_id = Uuid::parse_str(&row.try_get::<String, _>("user_id").ok()?).ok()?;
            let role_id = Uuid::parse_str(&row.try_get::<String, _>("role_id").ok()?).ok()?;
            Some((user_id, role_id))
        })
        .collect();

    let members = member_ids(state, server_id).await;
    let Ok(overrides) = channel_overrides(state, channel_id).await else {
        return Vec::new();
    };
    let everyone = roles.iter().find(|role| role.2).map(|(id, _, _)| *id);

    members
        .into_iter()
        .filter(|user_id| {
            if Some(*user_id) == owner {
                return true;
            }
            let mut base = Permissions::default();
            let mut role_ids = Vec::new();
            for (role_id, permissions, managed) in &roles {
                let assigned = *managed
                    || assignments
                        .iter()
                        .any(|(user, role)| user == user_id && role == role_id);
                if assigned {
                    base = base.union(*permissions);
                    role_ids.push(*role_id);
                }
            }
            apply_overrides(base, &overrides, &role_ids, everyone).implies(action.permission())
        })
        .collect()
}

/// Send a live event about one channel to the members who may view it right
/// now. Every channel-scoped event goes out through here, so it follows the
/// same rules as reading the channel over HTTP.
pub async fn send_to_channel(
    state: &AppState,
    server_id: Uuid,
    channel_id: Uuid,
    event: ServerEvent,
) {
    let viewers = members_with_permission(state, server_id, channel_id, Action::ViewChannel).await;
    state.hub.send_to_server(server_id, &viewers, event).await;
}

/// The channels of `server_id` the user may see: those whose channel-level
/// overrides leave them [`Permissions::VIEW_CHANNEL`].
pub async fn visible_channels(
    state: &AppState,
    ctx: &RoleContext,
    server_id: Uuid,
    channels: Vec<carbonis_protocol::Channel>,
) -> Result<Vec<carbonis_protocol::Channel>> {
    if ctx.is_owner {
        return Ok(channels);
    }
    let role_ids = applicable_role_ids(state, server_id, ctx.user_id).await;
    let everyone = everyone_role_id(state, server_id).await;
    let mut out = Vec::with_capacity(channels.len());
    for channel in channels {
        let overrides = channel_overrides(state, channel.id).await?;
        let permissions = apply_overrides(ctx.permissions, &overrides, &role_ids, everyone);
        if permissions.implies(Permissions::VIEW_CHANNEL) {
            out.push(channel);
        }
    }
    Ok(out)
}

fn uuid_column(rows: &[sqlx::sqlite::SqliteRow], column: &str) -> Vec<Uuid> {
    rows.iter()
        .filter_map(|row| row.try_get::<String, _>(column).ok())
        .filter_map(|s| Uuid::parse_str(&s).ok())
        .collect()
}

/// The actor must hold [`Permissions::MANAGE_ROLES`] (or own the server).
pub async fn require_manage_roles(
    state: &AppState,
    actor_id: Uuid,
    server_id: Uuid,
) -> Result<RoleContext> {
    let ctx = role_context(state, actor_id, server_id)
        .await?
        .ok_or(AppError::Forbidden)?;
    if !ctx.is_owner && !ctx.permissions.implies(Permissions::MANAGE_ROLES) {
        return Err(AppError::Denied(
            "you need the Manage Roles permission to manage roles".into(),
        ));
    }
    Ok(ctx)
}

/// Load `role_id` and verify the actor may manage it: the role must belong to
/// the server and sit strictly below the actor's highest role. The owner may
/// manage any role.
///
/// The error names the role and the rule it broke, so a client can show the
/// user what to do instead of a bare 403.
pub async fn require_can_manage_role(
    state: &AppState,
    actor: &RoleContext,
    server_id: Uuid,
    role_id: Uuid,
) -> Result<Role> {
    let row = sqlx::query(
        "SELECT id, server_id, name, position, permissions, managed, created_at
         FROM roles WHERE id = ? AND server_id = ?",
    )
    .bind(role_id.to_string())
    .bind(server_id.to_string())
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;

    let role = role_from_row(&row);
    if !actor.is_owner && role.position >= actor.highest_position {
        return Err(AppError::Denied(format!(
            "\"{}\" is not below your highest role, so you cannot manage it",
            role.name
        )));
    }
    Ok(role)
}

/// A member may only grant permissions they hold themselves. The owner holds
/// everything and may grant anything.
pub fn check_grantable(actor: &RoleContext, granted: Permissions) -> Result<()> {
    if actor.is_owner || actor.permissions.implies(granted) {
        Ok(())
    } else {
        let missing: Vec<&str> = carbonis_protocol::PERMISSION_BITS
            .iter()
            .filter(|(bit, _)| granted.contains(*bit) && !actor.permissions.contains(*bit))
            .map(|(_, name)| *name)
            .collect();
        Err(AppError::Denied(format!(
            "you cannot grant {} because you do not hold it yourself",
            missing.join(", ")
        )))
    }
}

/// The actor must hold [`Permissions::TIMEOUT_MEMBERS`] (or own the server),
/// and the target must be a member of the server who is not the owner and
/// sits strictly below the actor's highest role.
///
/// The error names the rule it broke, so a client can show the user what to
/// do instead of a bare 403.
pub async fn require_can_timeout(
    state: &AppState,
    actor_id: Uuid,
    server_id: Uuid,
    target_id: Uuid,
) -> Result<RoleContext> {
    let actor = role_context(state, actor_id, server_id)
        .await?
        .ok_or(AppError::Forbidden)?;
    if !actor.is_owner && !actor.permissions.implies(Permissions::TIMEOUT_MEMBERS) {
        return Err(AppError::Denied(
            "you need the Timeout Members permission to time out members".into(),
        ));
    }
    let target = role_context(state, target_id, server_id)
        .await?
        .ok_or(AppError::NotFound)?;
    if target.is_owner {
        return Err(AppError::Denied(
            "the server owner cannot be timed out".into(),
        ));
    }
    if !actor.is_owner && target.highest_position >= actor.highest_position {
        return Err(AppError::Denied(
            "that member is ranked at or above your own highest role".into(),
        ));
    }
    Ok(actor)
}

/// The roles assigned to a member (not counting `@everyone`).
pub async fn member_role_ids(state: &AppState, server_id: Uuid, user_id: Uuid) -> Vec<Uuid> {
    sqlx::query("SELECT role_id FROM member_roles WHERE server_id = ? AND user_id = ?")
        .bind(server_id.to_string())
        .bind(user_id.to_string())
        .fetch_all(&state.db)
        .await
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.try_get::<String, _>("role_id").ok())
                .filter_map(|s| Uuid::parse_str(&s).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The Unix millisecond timestamp until which `user_id` is timed out on
/// `server_id`, or `None` when they are not timed out (or the timeout has
/// already expired).
///
/// This is the single source of truth for whether a member is currently muted
/// in a server; the routes use it to refuse writes.
pub async fn timeout_until(
    state: &AppState,
    user_id: Uuid,
    server_id: Uuid,
) -> Result<Option<i64>> {
    let now = crate::auth::now_ms();
    let row = sqlx::query(
        "SELECT expires_at FROM member_timeouts
         WHERE server_id = ? AND user_id = ? AND expires_at > ?",
    )
    .bind(server_id.to_string())
    .bind(user_id.to_string())
    .bind(now)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.and_then(|r| r.try_get::<i64, _>("expires_at").ok()))
}

/// The caller holds the Ban Members permission (the owner implicitly does).
pub async fn require_ban_permission(
    state: &AppState,
    actor_id: Uuid,
    server_id: Uuid,
) -> Result<RoleContext> {
    let actor = role_context(state, actor_id, server_id)
        .await?
        .ok_or(AppError::Forbidden)?;
    if !actor.is_owner && !actor.permissions.implies(Permissions::BAN_MEMBERS) {
        return Err(AppError::Denied(
            "you need the Ban Members permission to ban members".into(),
        ));
    }
    Ok(actor)
}

/// Ban a member: the Ban Members permission plus the role-ranking rules of
/// timeouts (the owner cannot be banned, and the target must rank below the
/// actor's highest role).
pub async fn require_can_ban(
    state: &AppState,
    actor_id: Uuid,
    server_id: Uuid,
    target_id: Uuid,
) -> Result<RoleContext> {
    let actor = require_ban_permission(state, actor_id, server_id).await?;
    let target = role_context(state, target_id, server_id)
        .await?
        .ok_or(AppError::NotFound)?;
    if target.is_owner {
        return Err(AppError::Denied("the server owner cannot be banned".into()));
    }
    if !actor.is_owner && target.highest_position >= actor.highest_position {
        return Err(AppError::Denied(
            "that member is ranked at or above your own highest role".into(),
        ));
    }
    Ok(actor)
}

/// Refuse a write from a member who is currently timed out on this server.
///
/// A timed-out member can still read, but cannot post, react or speak. This is
/// the server-side enforcement of the timeout (NFR-2): the check happens on
/// every write, so a direct API call cannot bypass it.
pub async fn require_not_timed_out(state: &AppState, user_id: Uuid, server_id: Uuid) -> Result<()> {
    if let Some(expires_at) = timeout_until(state, user_id, server_id).await? {
        return Err(AppError::Denied(format!(
            "you are timed out in this server until {expires_at}"
        )));
    }
    Ok(())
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

/// Decode the permission bitset stored as a signed 64-bit integer.
pub(crate) fn role_permissions(row: &sqlx::sqlite::SqliteRow) -> Permissions {
    Permissions(row.try_get::<i64, _>("permissions").unwrap_or(0) as u64)
}

/// Build a [`Role`] from a `roles` row.
pub(crate) fn role_from_row(row: &sqlx::sqlite::SqliteRow) -> Role {
    Role {
        id: row
            .try_get::<String, _>("id")
            .ok()
            .and_then(|s| Uuid::parse_str(&s).ok())
            .unwrap_or_default(),
        server_id: row
            .try_get::<String, _>("server_id")
            .ok()
            .and_then(|s| Uuid::parse_str(&s).ok())
            .unwrap_or_default(),
        name: row.try_get("name").unwrap_or_default(),
        position: row.try_get("position").unwrap_or(0),
        permissions: role_permissions(row),
        managed: row.try_get::<i64, _>("managed").unwrap_or(0) != 0,
        created_at: row.try_get("created_at").unwrap_or(0),
    }
}
