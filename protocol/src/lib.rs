//! Types shared by the Carbonis client and server: the REST payloads and the
//! events pushed over the WebSocket.
//!
//! Timestamps are Unix milliseconds so both sides can format them without
//! agreeing on a date library.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A registered user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub username: String,
    pub created_at: i64,
}

/// A server, for example one per game.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    pub created_at: i64,
}

/// The kind of a channel. Only text channels exist so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Text,
}

/// A channel inside a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    pub id: Uuid,
    pub server_id: Uuid,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i64,
    pub created_at: i64,
}

/// A quote of the message a reply refers to.
///
/// `author_name` and `excerpt` are `None` when the parent message is gone
/// (deleted or otherwise unavailable): the reply still shows, and says so.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyReference {
    /// The parent message id, so the client can jump to it.
    pub id: i64,
    /// The parent's author, or `None` if the parent is unavailable.
    pub author_name: Option<String>,
    /// An excerpt of the parent's text, or `None` if the parent is unavailable.
    pub excerpt: Option<String>,
}

/// One emoji reaction on a message: the emoji, how many users reacted with
/// it, and which users those are (so the client can highlight the viewer's
/// own reactions).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub emoji: String,
    pub count: i64,
    pub user_ids: Vec<Uuid>,
}

/// A chat message. `id` is assigned by the server and grows monotonically,
/// which is what history pagination and catch-up order by.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub channel_id: Uuid,
    pub author_id: Uuid,
    pub author_name: String,
    pub content: String,
    pub created_at: i64,
    /// The message this one replies to, with a quote of its parent.
    pub reply_to: Option<ReplyReference>,
    /// Emoji reactions on this message, ordered by first reaction.
    pub reactions: Vec<Reaction>,
    /// Whether this message was posted through an incoming webhook. The
    /// author name of a webhook message is the webhook's display name, not a
    /// member's username.
    #[serde(default)]
    pub via_webhook: bool,
}

/// A set of permissions, stored as a bitset. Every permission is one bit;
/// a user's effective permissions are the union of the permissions of all
/// their roles (plus the server owner, who implicitly holds everything).
///
/// The bits are defined as [`Permissions`] constants. New features (voice,
/// streaming, moderation) add new bits here without changing the wire format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Permissions(pub u64);

impl Permissions {
    /// See a server's metadata, channel list and member list.
    pub const VIEW_SERVER: Self = Self(1u64 << 0);
    /// Read a channel's history.
    pub const VIEW_CHANNEL: Self = Self(1u64 << 1);
    /// Post a message in a channel.
    pub const POST_MESSAGE: Self = Self(1u64 << 2);
    /// Create a channel in a server.
    pub const CREATE_CHANNEL: Self = Self(1u64 << 3);
    /// Create invites for a server.
    pub const CREATE_INVITE: Self = Self(1u64 << 4);
    /// Change server settings. Owner-only in practice.
    pub const MANAGE_SERVER: Self = Self(1u64 << 5);
    /// Create, edit, reorder and delete roles, and assign roles to members.
    pub const MANAGE_ROLES: Self = Self(1u64 << 6);
    /// Kick members (moderation; enforced by a later ticket).
    pub const KICK_MEMBERS: Self = Self(1u64 << 7);
    /// Ban members (moderation; enforced by a later ticket).
    pub const BAN_MEMBERS: Self = Self(1u64 << 8);
    /// Time members out (moderation; enforced by a later ticket).
    pub const TIMEOUT_MEMBERS: Self = Self(1u64 << 9);
    /// Connect to a voice channel (voice; enforced by a later ticket).
    pub const CONNECT: Self = Self(1u64 << 10);
    /// Speak in a voice channel (voice; enforced by a later ticket).
    pub const SPEAK: Self = Self(1u64 << 11);
    /// Speak over everyone else (voice; enforced by a later ticket).
    pub const PRIORITY_SPEAKER: Self = Self(1u64 << 12);
    /// Turn on the camera (video; enforced by a later ticket).
    pub const VIDEO: Self = Self(1u64 << 13);
    /// Share a screen or game (streaming; enforced by a later ticket).
    pub const STREAM: Self = Self(1u64 << 14);
    /// Create, edit and cancel the server's scheduled events.
    pub const MANAGE_EVENTS: Self = Self(1u64 << 15);
    /// Create, view and revoke a channel's incoming webhooks.
    pub const MANAGE_WEBHOOKS: Self = Self(1u64 << 16);
    /// Holds every permission, present and future.
    pub const ADMINISTRATOR: Self = Self(1u64 << 63);

    /// The permissions every member gets through the server's `@everyone`
    /// role: enough to use a text server, nothing that manages it.
    pub const DEFAULT: Self = Self(
        Self::VIEW_SERVER.bits()
            | Self::VIEW_CHANNEL.bits()
            | Self::POST_MESSAGE.bits()
            | Self::CREATE_CHANNEL.bits()
            | Self::CREATE_INVITE.bits(),
    );

    /// The raw bitset.
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Whether every permission in `other` is held.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether `self` grants `other`, treating [`Permissions::ADMINISTRATOR`]
    /// as holding every permission.
    ///
    /// [`contains`](Self::contains) is a plain bit test, so ADMINISTRATOR does
    /// not contain the individual bits. This is the rule the server enforces,
    /// stated once here so the client can mirror it without special-casing the
    /// owner.
    pub const fn implies(self, other: Self) -> bool {
        let admin = Self::ADMINISTRATOR;
        self.contains(admin) || self.contains(other)
    }

    /// The union of two permission sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether no permission is held.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Every permission bit with its display name, in bit order.
///
/// The client builds its permission editor from this list, and the server uses
/// it to name the permissions a caller is missing. A new feature (voice,
/// streaming, moderation) adds a bit and a name here and both sides follow.
pub const PERMISSION_BITS: &[(Permissions, &str)] = &[
    (Permissions::VIEW_SERVER, "View Server"),
    (Permissions::VIEW_CHANNEL, "View Channel"),
    (Permissions::POST_MESSAGE, "Post Message"),
    (Permissions::CREATE_CHANNEL, "Create Channel"),
    (Permissions::CREATE_INVITE, "Create Invite"),
    (Permissions::MANAGE_SERVER, "Manage Server"),
    (Permissions::MANAGE_ROLES, "Manage Roles"),
    (Permissions::KICK_MEMBERS, "Kick Members"),
    (Permissions::BAN_MEMBERS, "Ban Members"),
    (Permissions::TIMEOUT_MEMBERS, "Timeout Members"),
    (Permissions::CONNECT, "Connect"),
    (Permissions::SPEAK, "Speak"),
    (Permissions::PRIORITY_SPEAKER, "Priority Speaker"),
    (Permissions::VIDEO, "Video"),
    (Permissions::STREAM, "Stream"),
    (Permissions::MANAGE_EVENTS, "Manage Events"),
    (Permissions::MANAGE_WEBHOOKS, "Manage Webhooks"),
    (Permissions::ADMINISTRATOR, "Administrator"),
];

/// The permissions that can be overridden per channel, with their display
/// names, in bit order.
///
/// These are the permissions that describe what a member may do *in a
/// channel*; the rest (managing the server, managing roles, creating
/// channels, inviting) stay server-wide. The client builds the channel
/// override editor from this list and the server masks overrides to it, so a
/// new channel-level feature adds a bit here and both sides follow.
pub const CHANNEL_PERMISSION_BITS: &[(Permissions, &str)] = &[
    (Permissions::VIEW_CHANNEL, "View Channel"),
    (Permissions::POST_MESSAGE, "Post Message"),
    (Permissions::CONNECT, "Connect"),
    (Permissions::SPEAK, "Speak"),
    (Permissions::PRIORITY_SPEAKER, "Priority Speaker"),
    (Permissions::VIDEO, "Video"),
    (Permissions::STREAM, "Stream"),
];

/// The mask of every channel-level permission bit.
pub const CHANNEL_PERMISSIONS: Permissions = Permissions(
    Permissions::VIEW_CHANNEL.bits()
        | Permissions::POST_MESSAGE.bits()
        | Permissions::CONNECT.bits()
        | Permissions::SPEAK.bits()
        | Permissions::PRIORITY_SPEAKER.bits()
        | Permissions::VIDEO.bits()
        | Permissions::STREAM.bits(),
);

impl Permissions {
    /// Keep only the channel-level bits, dropping everything server-wide.
    pub const fn channel_level(self) -> Self {
        Self(self.0 & CHANNEL_PERMISSIONS.0)
    }
}

/// How one role's channel-level permission is set on one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OverrideState {
    /// Follow the role's server-wide permission.
    Inherit,
    /// Granted in this channel, whatever the role says server-wide.
    Allow,
    /// Refused in this channel, whatever the role says server-wide.
    Deny,
}

/// One role's setting for one channel-level permission on one channel.
///
/// This is the unit the channel-settings screen edits and the wire format
/// carries: a channel's overrides are the list of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOverride {
    pub role_id: Uuid,
    /// One of the bits in [`CHANNEL_PERMISSION_BITS`].
    pub permission: Permissions,
    pub state: OverrideState,
}

impl std::ops::BitOr for Permissions {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Permissions {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// A role inside a server. Roles carry server-wide permissions; a member's
/// effective permissions are the union of the permissions of all their roles.
/// `position` orders roles: a higher position is a "higher" role, and members
/// may only manage roles strictly below their own highest role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub id: Uuid,
    pub server_id: Uuid,
    pub name: String,
    pub position: i64,
    pub permissions: Permissions,
    /// The `@everyone` role every server has. It applies to all members and
    /// can be edited, but never deleted.
    pub managed: bool,
    pub created_at: i64,
}

/// A member of a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub user_id: Uuid,
    pub username: String,
    pub joined_at: i64,
    /// The roles assigned to this member (not counting `@everyone`).
    pub role_ids: Vec<Uuid>,
    /// Whether this member is a bot. Bots are ordinary members for
    /// permissions; the flag is only for display.
    pub is_bot: bool,
    /// Unix milliseconds when this member's timeout ends, or `None` when
    /// they are not timed out. Only present while the timeout is active.
    #[serde(default)]
    pub timeout_until: Option<i64>,
}

/// Everything the client needs to show one server: its metadata, channels and
/// members. Returned by the server-detail and join endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDetail {
    pub server: Server,
    pub channels: Vec<Channel>,
    pub members: Vec<Member>,
    /// All roles of the server, ordered by position.
    pub roles: Vec<Role>,
}

/// An invite that lets a user join a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub code: String,
    pub server_id: Uuid,
    pub server_name: String,
    pub created_at: i64,
}

/// What a join link looks like. The client accepts either the bare code or a
/// full link of this shape.
pub const INVITE_LINK_PREFIX: &str = "carbonis://join/";

// ---------------------------------------------------------------------------
// REST payloads
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    /// Optional; defaults to the part of the email before the `@`.
    pub username: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuthResponse {
    pub token: String,
    pub user: User,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateServerRequest {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateChannelRequest {
    pub name: String,
    /// Defaults to text.
    pub kind: Option<ChannelKind>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
    /// The message this one replies to. Must exist in the same channel.
    pub reply_to: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateRoleRequest {
    pub name: String,
    /// Server-wide permissions of the new role. Defaults to none.
    pub permissions: Option<Permissions>,
    /// Display order. Defaults to the top (one above the highest role).
    pub position: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateRoleRequest {
    pub name: Option<String>,
    /// Replaces the role's permissions. The caller must hold every permission
    /// they grant (unless they are the owner).
    pub permissions: Option<Permissions>,
    /// New display order. The caller may not move a role above their own
    /// highest role.
    pub position: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetMemberRolesRequest {
    /// The roles to assign to the member, replacing all of its current ones.
    /// `@everyone` always applies and is not listed here.
    pub role_ids: Vec<Uuid>,
}

/// The body for timing a member out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimeoutMemberRequest {
    /// How long the timeout lasts, in seconds. Between 1 and 28 days.
    pub duration_secs: i64,
}

/// An active timeout on a member: until when it runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberTimeout {
    pub user_id: Uuid,
    /// Unix milliseconds when the timeout ends.
    pub expires_at: i64,
}

/// The body for creating a bot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateBotRequest {
    /// The bot's display name, used as its username in chats and member lists.
    pub name: String,
}

/// A conversation (DM or, later, group chat).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Conversation {
    pub id: Uuid,
    /// "dm" for one-to-one; "group" reserved for group chats.
    pub kind: String,
    /// The other participant (for DMs).
    pub recipient: User,
    pub created_at: i64,
}

/// Request body for starting a DM.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartDmRequest {
    pub user_id: Uuid,
}

/// A message in a conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub id: i64,
    pub conversation_id: Uuid,
    pub sender_id: Uuid,
    pub sender_name: String,
    pub content: String,
    pub created_at: i64,
}

/// A page of conversation messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversationMessagesResponse {
    pub messages: Vec<ConversationMessage>,
    pub has_more: bool,
}

/// A bot is an ordinary member: it holds the permissions of its roles and
/// nothing more. `token` is only present in the responses of the create and
/// reset-token endpoints, which are the only times the owner is handed the
/// secret; the list endpoint never returns it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bot {
    /// The bot's user id. It is a member like any other.
    pub id: Uuid,
    pub username: String,
    /// The user that owns the bot and may reset its token.
    pub owner_id: Uuid,
    pub created_at: i64,
    /// The bot token, present only on create and reset.
    pub token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetChannelOverridesRequest {
    /// The channel's overrides after the change, replacing all of its current
    /// ones. Only entries that differ from "inherit" need to be listed; a
    /// role with no entry follows its server-wide permissions.
    pub overrides: Vec<ChannelOverride>,
}

/// The body for creating an incoming webhook.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateWebhookRequest {
    /// The webhook's display name. Messages it posts show this name unless
    /// the post carries its own display name.
    pub name: String,
}

/// An incoming webhook for a channel: a secret address that lets an external
/// service post into the channel without an account.
///
/// The address is `POST /api/webhooks/{token}` with a JSON body of
/// [`WebhookMessageRequest`]. `token` is the secret half of the address: it
/// is only present in the response of the create endpoint, the only time the
/// creator is handed it; the list endpoint never returns it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Webhook {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub server_id: Uuid,
    pub name: String,
    /// The user that created the webhook and may revoke it.
    pub created_by: Uuid,
    pub created_at: i64,
    /// Whether the webhook has been revoked. A revoked webhook refuses posts.
    pub revoked: bool,
    /// The secret token, present only on create.
    pub token: Option<String>,
}

/// The body posted to a webhook address.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebhookMessageRequest {
    /// The message text. Must be 1-2000 characters.
    pub content: String,
    /// The display name for the message. Defaults to the webhook's name.
    pub username: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessagesResponse {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// Whether more (older) messages exist before the first one returned.
    pub has_more: bool,
}

/// The error body every failing request answers with.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

// ---------------------------------------------------------------------------
// WebSocket events
// ---------------------------------------------------------------------------

/// An event pushed to a connected client. The server only sends events to
/// users who are allowed to see them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    /// Sent right after the socket is authenticated.
    Ready,
    MessageCreated {
        server_id: Uuid,
        channel_id: Uuid,
        message: Message,
    },
    /// The reactions on one message changed.
    MessageReactionsUpdated {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
        reactions: Vec<Reaction>,
    },
    MessageDeleted {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
    },
    ChannelCreated {
        server_id: Uuid,
        channel: Channel,
    },
    ServerCreated {
        server: Server,
    },
    /// Sent to the user that just joined, with everything needed to show it.
    ServerJoined {
        server: Server,
        channels: Vec<Channel>,
    },
    MemberJoined {
        server_id: Uuid,
        member: Member,
    },
    /// A role was created. Sent to every member of the server.
    RoleCreated {
        server_id: Uuid,
        role: Role,
    },
    /// A role's name, permissions or position changed. Sent to every member
    /// of the server; members' effective permissions change with it.
    RoleUpdated {
        server_id: Uuid,
        role: Role,
    },
    /// A role was deleted. Members that had it lose its permissions.
    RoleDeleted {
        server_id: Uuid,
        role_id: Uuid,
    },
    /// The roles assigned to a member changed. Sent to every member of the
    /// server so member lists stay in sync.
    MemberRolesUpdated {
        server_id: Uuid,
        user_id: Uuid,
        role_ids: Vec<Uuid>,
    },
    /// A new direct message. Sent to every connected socket of both
    /// conversation participants.
    DmMessageCreated {
        conversation_id: Uuid,
        message: ConversationMessage,
    },
    /// A member was timed out. Sent to every member of the server; the
    /// timed-out member sees until when the timeout runs.
    MemberTimedOut {
        server_id: Uuid,
        user_id: Uuid,
        /// Unix milliseconds when the timeout ends.
        expires_at: i64,
    },
    /// A member's timeout was removed early. Sent to every member of the
    /// server.
    MemberTimeoutRemoved {
        server_id: Uuid,
        user_id: Uuid,
    },
    /// A channel's per-role permission overrides changed. Sent to every member
    /// of the server: members' abilities in that channel change with it, and a
    /// channel that just became hidden disappears from their channel list,
    /// without reconnecting.
    ChannelOverridesUpdated {
        server_id: Uuid,
        channel_id: Uuid,
        overrides: Vec<ChannelOverride>,
    },
    /// A scheduled event was created. Sent to every member of the server.
    EventCreated {
        server_id: Uuid,
        event: ScheduledEvent,
    },
    /// A scheduled event was edited. Sent to every member of the server.
    EventUpdated {
        server_id: Uuid,
        event: ScheduledEvent,
    },
    /// A scheduled event was cancelled. Sent to every member of the server.
    EventDeleted {
        server_id: Uuid,
        event_id: Uuid,
    },
    /// A member marked or unmarked their interest in an event.
    EventInterest {
        server_id: Uuid,
        event_id: Uuid,
        user_id: Uuid,
        interested: bool,
    },
    /// The event is starting now: the in-app notice.
    EventStarting {
        server_id: Uuid,
        event: ScheduledEvent,
    },
    /// An Activity was started in a channel, or its participant list changed.
    /// Sent to every participant of the Activity so the list stays in sync.
    ActivityStarted {
        server_id: Uuid,
        channel_id: Uuid,
        activity: Activity,
        participants: Vec<ActivityParticipant>,
    },
    /// A member joined an Activity that was already running.
    ActivityJoined {
        server_id: Uuid,
        channel_id: Uuid,
        activity_id: Uuid,
        participant: ActivityParticipant,
        participants: Vec<ActivityParticipant>,
    },
    /// A member left an Activity.
    ActivityLeft {
        server_id: Uuid,
        channel_id: Uuid,
        activity_id: Uuid,
        user_id: Uuid,
    },
    /// A message relayed between the participants of one Activity. The
    /// payload is opaque to the server: it is whatever the Activity's web app
    /// sends, forwarded to the other participants unchanged.
    ActivityMessage {
        server_id: Uuid,
        channel_id: Uuid,
        activity_id: Uuid,
        from: ActivityParticipant,
        payload: serde_json::Value,
    },
}

/// A scheduled event in a server.
///
/// `starts_at` is Unix milliseconds; clients format it in their own time zone.
/// An event points either at one of the server's channels (`channel_id`) or at
/// a free-text place (`place`), or at neither.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledEvent {
    pub id: Uuid,
    pub server_id: Uuid,
    pub name: String,
    pub description: String,
    pub starts_at: i64,
    pub channel_id: Option<Uuid>,
    pub place: Option<String>,
    pub created_by: Uuid,
    pub created_by_name: String,
    pub created_at: i64,
    /// The members who marked interest, oldest first.
    pub interested: Vec<Uuid>,
}

/// Creating a scheduled event.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateEventRequest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Unix milliseconds.
    pub starts_at: i64,
    #[serde(default)]
    pub channel_id: Option<Uuid>,
    #[serde(default)]
    pub place: Option<String>,
}

/// Editing a scheduled event. Only the fields present are changed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateEventRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub starts_at: Option<i64>,
    #[serde(default)]
    pub channel_id: Option<Uuid>,
    /// `channel_id` alone cannot express "remove the channel", because an
    /// absent field means "keep". Set this to clear the event's channel.
    #[serde(default)]
    pub clear_channel: bool,
    #[serde(default)]
    pub place: Option<String>,
}

/// Marking or unmarking interest in an event.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetInterestRequest {
    pub interested: bool,
}

/// Extract the invite code from what the user pasted: either the bare code or
/// a `carbonis://join/<code>` link.
pub fn invite_code_from_input(input: &str) -> &str {
    let input = input.trim();
    match input.strip_prefix(INVITE_LINK_PREFIX) {
        Some(rest) => rest.trim_end_matches('/'),
        None => input,
    }
}

// ---------------------------------------------------------------------------
// Activities (ticket #17): embedded games and apps inside a channel
// ---------------------------------------------------------------------------

/// A web app (a game or a tool) that members can run together inside a
/// channel.
///
/// An Activity is registered by a developer application and identified by a
/// URL. It runs in a sandboxed webview with a small message bridge: the web
/// app is told the current user's display name and the participant list, and
/// messages it sends are relayed to the other participants. It is never given
/// the user's session token, file access, or access to other channels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub id: Uuid,
    pub name: String,
    /// The web app's URL, loaded in the sandboxed webview.
    pub url: String,
    pub description: String,
    pub created_by: Uuid,
    pub created_by_name: String,
    /// Unix milliseconds.
    pub created_at: i64,
}

/// A member taking part in an Activity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityParticipant {
    pub user_id: Uuid,
    pub username: String,
}

/// Registering a new Activity (a web app) so members can run it in a channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateActivityRequest {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub description: String,
}

/// Starting or joining an Activity in a channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JoinActivityRequest {
    pub activity_id: Uuid,
}

/// An Activity that is currently running in a channel, with the members taking
/// part in it. Returned by the channel's running-activities endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunningActivity {
    pub activity: Activity,
    pub participants: Vec<ActivityParticipant>,
}

/// A message sent from a client to the server over the WebSocket.
///
/// The socket is otherwise push-only; these frames drive the Activity relay.
/// Every frame is authenticated by the socket's token and authorized against
/// the channel before anything is forwarded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientEvent {
    /// Take part in an Activity running in a channel. The first member to
    /// send this starts the Activity; later members join it.
    ActivityJoin { channel_id: Uuid, activity_id: Uuid },
    /// Stop taking part in an Activity.
    ActivityLeave { channel_id: Uuid, activity_id: Uuid },
    /// Send an opaque payload to the other participants of an Activity.
    ActivityMessage {
        channel_id: Uuid,
        activity_id: Uuid,
        payload: serde_json::Value,
    },
}
