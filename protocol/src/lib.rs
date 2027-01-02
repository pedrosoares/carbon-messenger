//! Types shared by the Carbonis client and server: the REST payloads and the
//! events pushed over the WebSocket.
//!
//! Timestamps are Unix milliseconds so both sides can format them without
//! agreeing on a date library.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A registered user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub username: String,
    pub created_at: i64,
    /// The profile picture, as the `GET /api/users/{id}/avatar` path with a
    /// `?v=` version, or `None` when the user shows initials (ticket #69).
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// The verification level a server requires before new members may post.
///
/// The server owner picks one of these in server settings. A member who does
/// not meet the level is refused when they try to post and is told why; the
/// server owner and members who hold a role are always exempt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevel {
    /// No verification: anyone may post. The default.
    #[default]
    None,
    /// The account must be at least `verification_duration_secs` old.
    AccountAge,
    /// The member must have been in the server for at least
    /// `verification_duration_secs`.
    Membership,
}

/// A server, for example one per game.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    pub created_at: i64,
    /// The verification level new members must meet before posting.
    pub verification_level: VerificationLevel,
    /// How old the account / membership must be, in seconds, for the chosen
    /// level. Ignored when [`verification_level`](Self::verification_level)
    /// is [`VerificationLevel::None`].
    pub verification_duration_secs: i64,
    /// The server icon, as the `GET /api/servers/{id}/icon` path with a
    /// `?v=` version, or `None` when the server shows initials (ticket #69).
    #[serde(default)]
    pub icon_url: Option<String>,
}

/// The kind of a channel. Text channels carry messages; voice channels are
/// drop-in audio rooms a member joins and leaves with one click.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    /// An ordinary chat channel.
    Text,
    /// A drop-in voice channel.
    Voice,
    /// An announcement channel: only roles holding the Post Announcements
    /// permission post into it, and everyone with access reads it. Other
    /// servers may follow it, and new announcements are copied into a channel
    /// of their choosing with the source shown.
    Announcement,
    /// A forum channel: members create titled posts instead of chatting.
    Forum,
    /// A stage channel: a larger-talk format where only invited speakers
    /// publish audio and the audience listens. Audience members raise a hand
    /// to be invited on stage (ticket #11).
    Stage,
}

/// A titled post in a forum channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumPost {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub author_id: Uuid,
    pub author_name: String,
    pub title: String,
    /// The post's text: the first message of its discussion.
    pub content: String,
    /// The id of that message, which is what a search hit points at.
    pub message_id: i64,
    pub created_at: i64,
    /// The time of the newest reply, or the post's creation time when it has
    /// none (ticket #59). The "Latest activity" order uses it.
    pub last_activity_at: i64,
    /// The forum tags picked for this post (ticket #60), by name order.
    #[serde(default)]
    pub tags: Vec<ForumTag>,
}

/// A tag a forum channel's managers define, which members put on posts
/// (ticket #60). Useful for bug reports and feedback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumTag {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub name: String,
}

/// Adding a tag to a forum channel. Needs Manage Channels.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateForumTagRequest {
    /// 1-30 characters, unique within the channel.
    pub name: String,
}

/// The tags of a forum channel, by name.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForumTagsResponse {
    pub tags: Vec<ForumTag>,
}

/// How a forum channel's post list is ordered (ticket #59).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostSort {
    /// By the time of the newest reply, or the post's creation time when it
    /// has none. Replies move a post to the top.
    #[default]
    LatestActivity,
    /// By creation time. Replies do not move a post.
    Newest,
}

/// The query of the post list: how to order it.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ListPostsQuery {
    #[serde(default)]
    pub sort: PostSort,
}

/// Creating a forum post.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateForumPostRequest {
    /// 1-100 characters.
    pub title: String,
    /// 1-2000 characters.
    pub content: String,
    /// The channel's tags to put on the post (ticket #60). Only used when a
    /// post is created; replies leave it empty.
    #[serde(default)]
    pub tag_ids: Vec<Uuid>,
}

/// The posts of a forum channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForumPostsResponse {
    /// In the order asked for by `ListPostsQuery::sort`.
    pub posts: Vec<ForumPost>,
}

/// A thread: a conversation started from a message in a channel (ticket
/// #20). A thread belongs to the channel of its parent message, so whoever
/// cannot view that channel cannot read or post in the thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: Uuid,
    pub channel_id: Uuid,
    /// The message the thread was started from.
    pub parent_message_id: i64,
    pub title: String,
    pub created_by: Uuid,
    pub created_by_name: String,
    pub created_at: i64,
    /// How many messages have been posted in the thread.
    pub reply_count: i64,
    /// When the newest message was posted; equals `created_at` while the
    /// thread has no replies.
    pub last_message_at: i64,
}

/// Starting a thread from a message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateThreadRequest {
    /// The message to start the thread from; it must be a message of the
    /// channel the thread is created in.
    pub parent_message_id: i64,
    /// 1-100 characters.
    pub title: String,
}

/// The threads of a channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThreadsResponse {
    /// Newest activity first.
    pub threads: Vec<Thread>,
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

/// A file attached to a message.
///
/// The file itself is stored on the server (self-hosted, no third-party
/// storage) and is only served to members who can view the message it is
/// attached to. `content_type` is the MIME type recorded at upload time; the
/// client uses it to decide whether to show an inline image preview.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// The attachment id, which is also the download address's key.
    pub id: Uuid,
    /// The message this file is attached to, or `None` while the file has been
    /// uploaded but not yet sent as part of a message.
    #[serde(default)]
    pub message_id: Option<i64>,
    /// The original file name, as chosen by the uploader.
    pub filename: String,
    /// The MIME type recorded at upload time (e.g. `image/png`).
    pub content_type: String,
    /// The file size in bytes.
    pub size: i64,
    /// Unix milliseconds when the attachment was uploaded.
    pub created_at: i64,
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
    /// The announcement this message was copied from, when it is a copy made
    /// by following an announcement channel. Shows the source of the copy.
    #[serde(default)]
    pub forwarded_from: Option<ForwardedSource>,
    /// Files attached to this message, ordered by upload time. Empty for
    /// messages posted without attachments.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// The source of a copied announcement: the server and channel the original
/// was posted in. Stored denormalized on the copy, so the copy still shows
/// where it came from even if the source channel or server is later deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardedSource {
    pub server_id: Uuid,
    pub server_name: String,
    pub channel_id: Uuid,
    pub channel_name: String,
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
    /// Share a screen or game into a voice channel (streaming, ticket #29).
    pub const STREAM: Self = Self(1u64 << 14);
    /// Create, edit and cancel the server's scheduled events.
    pub const MANAGE_EVENTS: Self = Self(1u64 << 15);
    /// Create, view and revoke a channel's incoming webhooks.
    pub const MANAGE_WEBHOOKS: Self = Self(1u64 << 16);
    /// Post in an announcement channel. Announcement channels are read by
    /// everyone with access, but only roles holding this permission post.
    pub const POST_ANNOUNCEMENTS: Self = Self(1u64 << 17);
    /// Create, edit and delete the server's AutoMod message filters.
    pub const MANAGE_AUTOMOD: Self = Self(1u64 << 18);
    /// View the server's audit log of moderation actions.
    pub const VIEW_AUDIT_LOG: Self = Self(1u64 << 19);
    /// Manage a stage channel: invite speakers, move them back to the
    /// audience, and start or end the stage with a topic (ticket #11).
    pub const MANAGE_STAGE: Self = Self(1u64 << 20);
    /// Manage a forum channel's tags: add and delete them (ticket #60). Not
    /// part of [`Permissions::DEFAULT`]; the server owner always holds it.
    pub const MANAGE_CHANNELS: Self = Self(1u64 << 21);
    /// Holds every permission, present and future.
    pub const ADMINISTRATOR: Self = Self(1u64 << 63);

    /// The permissions every member gets through the server's `@everyone`
    /// role: enough to use a text server, drop into voice and share webcam
    /// video, nothing that manages it.
    pub const DEFAULT: Self = Self(
        Self::VIEW_SERVER.bits()
            | Self::VIEW_CHANNEL.bits()
            | Self::POST_MESSAGE.bits()
            | Self::CREATE_CHANNEL.bits()
            | Self::CREATE_INVITE.bits()
            | Self::CONNECT.bits()
            | Self::SPEAK.bits()
            | Self::VIDEO.bits(),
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
    (Permissions::POST_ANNOUNCEMENTS, "Post Announcements"),
    (Permissions::MANAGE_AUTOMOD, "Manage AutoMod"),
    (Permissions::VIEW_AUDIT_LOG, "View Audit Log"),
    (Permissions::MANAGE_STAGE, "Manage Stage"),
    (Permissions::MANAGE_CHANNELS, "Manage Channels"),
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
    (Permissions::POST_ANNOUNCEMENTS, "Post Announcements"),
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
        | Permissions::POST_ANNOUNCEMENTS.bits()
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
    /// The member's profile picture path with a `?v=` version, or `None`
    /// (ticket #69).
    #[serde(default)]
    pub avatar_url: Option<String>,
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
// search (ticket #6)
// ---------------------------------------------------------------------------

/// Where a search hit lives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchPlace {
    /// A message in a server channel.
    Channel {
        server_id: Uuid,
        server_name: String,
        channel_id: Uuid,
        channel_name: String,
    },
    /// A post in a forum channel (ticket #62), found by its title, its text
    /// or one of its replies. Clicking opens the post.
    Post {
        server_id: Uuid,
        server_name: String,
        channel_id: Uuid,
        channel_name: String,
        post_id: Uuid,
        post_title: String,
    },
    /// A message in a DM/group conversation.
    Dm {
        conversation_id: Uuid,
        with_username: String,
    },
}

/// One message matching a search query: the author, the content, the time
/// and the place it was posted in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: i64,
    pub author_id: Uuid,
    pub author_name: String,
    pub content: String,
    pub created_at: i64,
    pub place: SearchPlace,
}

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

/// The longest server name, in bytes.
pub const MAX_SERVER_NAME: usize = 64;

/// The body for renaming a server. The owner (or a member holding
/// `MANAGE_SERVER`) may.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateServerRequest {
    pub name: String,
}

/// The body for changing a server's verification level. The owner (or a
/// member holding `MANAGE_SERVER`) picks the level new members must meet
/// before posting. `duration_secs` is required for
/// [`VerificationLevel::AccountAge`] and [`VerificationLevel::Membership`]
/// and ignored for [`VerificationLevel::None`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateVerificationRequest {
    pub level: VerificationLevel,
    /// How old the account / membership must be, in seconds. Only used when
    /// `level` is not [`VerificationLevel::None`].
    #[serde(default)]
    pub duration_secs: i64,
}

/// The most channels a welcome screen suggests.
pub const MAX_WELCOME_CHANNELS: usize = 5;
/// The longest welcome description, in characters.
pub const MAX_WELCOME_DESCRIPTION: usize = 500;
/// The longest line under a suggested channel, in characters.
pub const MAX_WELCOME_LINE: usize = 100;

/// A server's welcome screen, as one caller sees it: channels they cannot view
/// are left out, and a disabled screen is empty unless they can edit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WelcomeScreen {
    pub server_id: Uuid,
    pub enabled: bool,
    pub description: String,
    pub channels: Vec<WelcomeChannel>,
    /// Whether to show it to the caller now: they are a new member who has
    /// not dismissed it.
    pub show: bool,
}

/// A suggested channel on a welcome screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WelcomeChannel {
    pub channel_id: Uuid,
    pub name: String,
    pub kind: ChannelKind,
    pub line: String,
}

/// Replacing a server's welcome screen.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UpdateWelcomeRequest {
    pub enabled: bool,
    pub description: String,
    /// In the order they are shown.
    pub channels: Vec<WelcomeSuggestion>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WelcomeSuggestion {
    pub channel_id: Uuid,
    pub line: String,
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
    /// Ids of attachments already uploaded to this channel that should be
    /// attached to the new message. Each must exist, belong to this channel
    /// and not already be attached to a message. Empty when the message has
    /// no files.
    #[serde(default)]
    pub attachment_ids: Vec<Uuid>,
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

/// The body for moving a role one step in the role list.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MoveRoleRequest {
    /// `true` moves the role one step up (towards the top of the list), `false`
    /// one step down.
    pub up: bool,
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
    /// Why, for the audit log.
    #[serde(default)]
    pub reason: Option<String>,
}

/// The optional body of the other moderation requests: ending a timeout,
/// banning and unbanning.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModerationRequest {
    /// Why, for the audit log.
    #[serde(default)]
    pub reason: Option<String>,
}

/// A kind of moderation action recorded in the audit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationAction {
    Timeout,
    TimeoutRemoval,
    Ban,
    Unban,
}

impl ModerationAction {
    /// The name used on the wire and in the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::TimeoutRemoval => "timeout_removal",
            Self::Ban => "ban",
            Self::Unban => "unban",
        }
    }

    /// The reverse of [`as_str`](Self::as_str).
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Timeout, Self::TimeoutRemoval, Self::Ban, Self::Unban]
            .into_iter()
            .find(|action| action.as_str() == name)
    }
}

/// One moderation action: who did what to whom, when and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    /// Grows with every entry; the paging cursor.
    pub id: i64,
    pub action: ModerationAction,
    pub actor_id: Uuid,
    pub actor_name: String,
    pub target_id: Uuid,
    pub target_name: String,
    pub reason: Option<String>,
    pub created_at: i64,
}

/// One page of a server's audit log.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditLogResponse {
    /// Newest first.
    pub entries: Vec<AuditLogEntry>,
    /// Whether older entries exist.
    pub has_more: bool,
}

/// An active timeout on a member: until when it runs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberTimeout {
    pub user_id: Uuid,
    /// Unix milliseconds when the timeout ends.
    pub expires_at: i64,
}

/// A member banned from a server: removed, and unable to rejoin by any
/// invite until the ban is lifted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BannedMember {
    pub user_id: Uuid,
    pub username: String,
    /// Unix milliseconds when the ban was applied.
    pub banned_at: i64,
}

/// What an AutoMod rule filters on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoModRuleKind {
    /// Block messages containing a word or phrase (case-insensitive).
    BlockedWord,
    /// Block messages containing links.
    BlockLinks,
    /// Limit how many messages a member may post per time window.
    RateLimit,
}

/// One automatic message filter of a server.
///
/// The server checks every message about to be posted against the server's
/// rules and blocks a match before it is stored or delivered, telling the
/// author why. Members holding any role listed in `exempt_role_ids` are not
/// filtered by this rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoModRule {
    pub id: Uuid,
    pub server_id: Uuid,
    pub kind: AutoModRuleKind,
    /// The word or phrase a [`AutoModRuleKind::BlockedWord`] rule matches,
    /// case-insensitively. `None` for the other kinds.
    pub pattern: Option<String>,
    /// Whether the rule is active. A disabled rule is kept but not enforced.
    pub enabled: bool,
    /// [`AutoModRuleKind::RateLimit`] only: the maximum number of messages a
    /// member may post per window. `None` for the other kinds.
    pub max_messages: Option<i64>,
    /// [`AutoModRuleKind::RateLimit`] only: the window length in seconds.
    /// `None` for the other kinds.
    pub window_secs: Option<i64>,
    /// Roles whose members are exempt from this rule.
    pub exempt_role_ids: Vec<Uuid>,
    pub created_at: i64,
}

/// The body for creating an AutoMod rule.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateAutoModRuleRequest {
    pub kind: AutoModRuleKind,
    /// Required for [`AutoModRuleKind::BlockedWord`]; ignored otherwise.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Required for [`AutoModRuleKind::RateLimit`]; ignored otherwise.
    #[serde(default)]
    pub max_messages: Option<i64>,
    /// Required for [`AutoModRuleKind::RateLimit`]; ignored otherwise.
    #[serde(default)]
    pub window_secs: Option<i64>,
    /// Roles whose members are exempt from this rule. Each must be a role of
    /// the server.
    #[serde(default)]
    pub exempt_role_ids: Vec<Uuid>,
}

/// The body for editing an AutoMod rule. Only the fields present are changed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UpdateAutoModRuleRequest {
    /// New word or phrase for a [`AutoModRuleKind::BlockedWord`] rule.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Turn the rule on or off.
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub max_messages: Option<i64>,
    #[serde(default)]
    pub window_secs: Option<i64>,
    /// Replaces the rule's exempt roles. An empty list exempts nobody.
    #[serde(default)]
    pub exempt_role_ids: Option<Vec<Uuid>>,
}

/// The body for creating a bot.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateBotRequest {
    /// The bot's display name, used as its username in chats and member lists.
    pub name: String,
}

/// The type of a slash command option's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOptionKind {
    String,
    Integer,
    Boolean,
}

/// One option a slash command accepts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOption {
    pub name: String,
    pub description: String,
    pub kind: CommandOptionKind,
    #[serde(default)]
    pub required: bool,
}

/// A slash command as a bot registers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDefinition {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub options: Vec<CommandOption>,
}

/// The body a bot sends to register its commands. The list replaces whatever
/// the bot had registered before.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterCommandsRequest {
    pub commands: Vec<CommandDefinition>,
}

/// A command that can be run in a channel, with the bot that handles it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub bot_id: Uuid,
    pub bot_name: String,
    #[serde(flatten)]
    pub command: CommandDefinition,
}

/// The value given for a command option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Boolean(bool),
    Integer(i64),
    String(String),
}

/// The body for running a command in a channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InvokeCommandRequest {
    pub bot_id: Uuid,
    pub name: String,
    #[serde(default)]
    pub options: BTreeMap<String, OptionValue>,
}

/// The body a bot sends to answer a command.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InteractionReplyRequest {
    pub content: String,
}

/// A conversation: a one-to-one direct message or a group chat.
///
/// DMs have exactly two members and no name; `recipient` is the other
/// participant. Groups have a `name` and any number of members;
/// `recipient` is `None`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Conversation {
    pub id: Uuid,
    /// "dm" for one-to-one; "group" for group chats.
    pub kind: String,
    /// The group's display name; `None` for DMs.
    #[serde(default)]
    pub name: Option<String>,
    /// The other participant of a DM; `None` for groups.
    #[serde(default)]
    pub recipient: Option<User>,
    pub created_at: i64,
}

/// Creating a group chat. `user_ids` must hold at least two distinct users
/// other than the creator, each sharing a server with the creator. `name` is
/// optional and defaults to "Group".
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateGroupRequest {
    #[serde(default)]
    pub name: Option<String>,
    pub user_ids: Vec<Uuid>,
}

/// A member of a conversation. Returned by the member-list and add-member
/// endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationMember {
    pub user_id: Uuid,
    pub username: String,
    /// Unix milliseconds.
    pub joined_at: i64,
}

/// Adding a user to a group chat.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddConversationMemberRequest {
    pub user_id: Uuid,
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

/// One person connected to a voice or stage channel, as shown in the channel
/// list to everyone who can see the channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceMember {
    pub user_id: Uuid,
    pub username: String,
    /// Their microphone is muted.
    pub muted: bool,
    /// Their webcam is on.
    pub camera: bool,
    /// They are sharing a screen or a game.
    pub streaming: bool,
}

/// Who is connected to one voice or stage channel. Channels with nobody in
/// them are left out of the server's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceChannelMembers {
    pub channel_id: Uuid,
    pub members: Vec<VoiceMember>,
}

/// What a client needs to connect to a voice channel's media server.
///
/// The server checks join permission before handing out the token, so a client
/// that was refused never receives one and cannot connect. The media-server
/// URL and the signing key come from the server's configuration, never from
/// the client, so switching backends is a server-side change only.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VoiceTokenResponse {
    /// The media server to connect to, e.g. `ws://localhost:7880`. Empty for
    /// the Cloudflare backend, which the client reaches through the server's
    /// `/voice/cloudflare/...` routes.
    pub url: String,
    /// A signed access token scoped to this channel's room. Empty for the
    /// Cloudflare backend.
    pub token: String,
    /// Whether the token allows publishing audio. The server sets this from
    /// the member's Speak permission and, in a stage channel, from whether
    /// they are a speaker (ticket #11). The client must not publish the
    /// microphone when this is false: the media server would reject the
    /// publish and fail the whole connection.
    pub can_publish: bool,
    /// Whether the token allows publishing webcam video. The server sets
    /// this from the member's Video permission (ticket #9); it is only true
    /// when [`can_publish`](Self::can_publish) is also true. The client must
    /// not publish the camera when this is false: the media server would
    /// reject the publish. The Cloudflare backend enforces the same rule on
    /// each camera publish.
    pub can_publish_video: bool,
    /// Whether the token allows streaming a screen or game (video and its
    /// audio). The server sets this from the member's Stream permission and,
    /// in a stage channel, from whether they are a speaker (tickets #28, #29).
    /// The client must not publish a stream when this is false. The
    /// Cloudflare backend enforces the same rule on each screen publish.
    /// Missing in responses from older servers,
    /// which means no share.
    #[serde(default)]
    pub can_stream: bool,
    /// Which backend the server runs: `livekit` or `cloudflare` (ticket #10).
    /// Older servers omit it, which means `livekit`.
    #[serde(default = "default_voice_backend")]
    pub backend: String,
    /// ICE servers (STUN/TURN) for the client's WebRTC connection to the
    /// Cloudflare backend, with short-lived credentials. Empty for LiveKit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ice_servers: Vec<IceServer>,
}

fn default_voice_backend() -> String {
    "livekit".into()
}

/// One ICE server for a WebRTC connection (ticket #10).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// An SDP offer (client to server) or answer (server to client) for the
/// Cloudflare voice backend (ticket #10).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudflareSdp {
    pub sdp: String,
}

/// The track sources a member can publish on the Cloudflare voice backend
/// (tickets #9, #28, #29, #30). The server checks the matching permission
/// for each one, the same rule the LiveKit token enforces.
pub mod cloudflare_source {
    /// The microphone; needs Speak (or a stage speaker).
    pub const MICROPHONE: &str = "microphone";
    /// The webcam; needs Video on top of publishing audio.
    pub const CAMERA: &str = "camera";
    /// A shared screen or window; needs Stream.
    pub const SCREEN_SHARE: &str = "screen_share";
    /// The audio of a shared screen; needs Stream.
    pub const SCREEN_SHARE_AUDIO: &str = "screen_share_audio";
    /// A streamed game window (ticket #29); needs Stream. Its own name, so a
    /// screen share and a game stream can run at the same time.
    pub const GAME_STREAM: &str = "game_stream";
    /// The audio of a streamed game; needs Stream.
    pub const GAME_STREAM_AUDIO: &str = "game_stream_audio";
}

/// An SDP offer for one track to publish, with the source it carries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudflarePublishRequest {
    pub sdp: String,
    /// One of the [`cloudflare_source`] names. Missing means the microphone,
    /// which is what the publish route carried before sources existed.
    #[serde(default = "default_cloudflare_source")]
    pub source: String,
}

fn default_cloudflare_source() -> String {
    cloudflare_source::MICROPHONE.into()
}

/// Asks the server to attach another participant's published microphone to
/// the caller's connection (Cloudflare voice backend, ticket #10).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudflareSubscribeRequest {
    /// The Cloudflare session that published the track.
    pub session_id: String,
    /// The published track's name.
    pub track_name: String,
    /// The caller's SDP offer, receive-only.
    pub sdp: String,
}

/// A microphone published in a voice channel on the Cloudflare backend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloudflarePublisher {
    pub user_id: Uuid,
    pub display_name: String,
    pub session_id: String,
    pub track_name: String,
}

/// The body for creating an incoming webhook.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateWebhookRequest {
    /// The webhook's display name. Messages it posts show this name unless
    /// the post carries its own display name.
    pub name: String,
    /// Signing secret. When set, the address only accepts posts whose
    /// `X-Hub-Signature-256` header is the HMAC-SHA256 of the body under it,
    /// as GitHub sends it. Never returned by the server.
    #[serde(default)]
    pub secret: Option<String>,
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

/// One answer option of an onboarding question. Picking it grants `role_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingOption {
    pub id: Uuid,
    pub label: String,
    /// The role the option grants. Always a role without management or
    /// moderation permissions.
    pub role_id: Uuid,
}

/// An onboarding question the server owner set up. A new member answers every
/// question on joining and receives the roles of the chosen options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingQuestion {
    pub id: Uuid,
    pub server_id: Uuid,
    pub prompt: String,
    pub options: Vec<OnboardingOption>,
}

/// The onboarding of a server as the calling member sees it: the questions
/// and whether the member has already been through them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnboardingStatus {
    pub completed: bool,
    pub questions: Vec<OnboardingQuestion>,
}

/// One option of a new onboarding question.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateOnboardingOptionRequest {
    pub label: String,
    pub role_id: Uuid,
}

/// The body for creating an onboarding question.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateOnboardingQuestionRequest {
    pub prompt: String,
    pub options: Vec<CreateOnboardingOptionRequest>,
}

/// One answer: the option the member picked for a question.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnboardingAnswer {
    pub question_id: Uuid,
    pub option_id: Uuid,
}

/// The body for completing the onboarding: one answer per question.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompleteOnboardingRequest {
    pub answers: Vec<OnboardingAnswer>,
}

/// The body posted to a webhook address.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebhookMessageRequest {
    /// The message text. Must be 1-2000 characters.
    pub content: String,
    /// The display name for the message. Defaults to the webhook's name.
    pub username: Option<String>,
}

/// The body for following an announcement channel: the channel of another
/// server that new announcements are copied into.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FollowChannelRequest {
    /// The server the announcements are copied into. Must be a different
    /// server from the announcement channel's, and the caller must manage it.
    pub server_id: Uuid,
    /// The text channel of that server the announcements are copied into.
    pub channel_id: Uuid,
}

/// One follow of an announcement channel: new messages posted into
/// `source_channel_id` are copied into `target_channel_id` of `target_server_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChannelFollow {
    pub source_channel_id: Uuid,
    pub target_server_id: Uuid,
    pub target_server_name: String,
    pub target_channel_id: Uuid,
    pub target_channel_name: String,
    /// The user that set the follow up.
    pub followed_by: Uuid,
    pub created_at: i64,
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
    /// A user changed or removed their profile picture (ticket #69). Sent to
    /// the user and to everyone who shares a server with them.
    UserAvatarUpdated {
        user_id: Uuid,
        avatar_url: Option<String>,
    },
    /// The owner changed or removed a server icon (ticket #69). Sent to the
    /// server's members.
    ServerIconUpdated {
        server_id: Uuid,
        icon_url: Option<String>,
    },
    MessageCreated {
        server_id: Uuid,
        channel_id: Uuid,
        message: Message,
    },
    /// A new thread was started in a channel. Sent to the members who may
    /// view the channel (ticket #20).
    ThreadCreated {
        server_id: Uuid,
        channel_id: Uuid,
        thread: Thread,
    },
    /// A message was posted in a thread. Sent to the members who may view
    /// the thread's channel (ticket #20).
    ThreadMessageCreated {
        server_id: Uuid,
        channel_id: Uuid,
        thread_id: Uuid,
        message: Message,
    },
    /// Someone ran one of a bot's slash commands. Sent only to that bot, which
    /// answers with `POST /api/interactions/{interaction_id}/reply`.
    CommandInvoked {
        server_id: Uuid,
        channel_id: Uuid,
        interaction_id: Uuid,
        command: String,
        options: BTreeMap<String, OptionValue>,
        user_id: Uuid,
        username: String,
    },
    /// The reactions on one message changed.
    MessageReactionsUpdated {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
        reactions: Vec<Reaction>,
    },
    /// The files attached to one message changed. Sent to every member who can
    /// view the channel, so attachments appear live without a reload.
    MessageAttachmentsUpdated {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
        attachments: Vec<Attachment>,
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
    /// A post was created in a forum channel. Sent only to members who may
    /// view that channel.
    ForumPostCreated {
        server_id: Uuid,
        post: ForumPost,
    },
    /// A reply was posted inside a forum post (ticket #58). Sent only to
    /// members who may view the channel, so the reply appears live for
    /// everyone reading that post and in no other channel.
    PostReplyCreated {
        server_id: Uuid,
        channel_id: Uuid,
        post_id: Uuid,
        message: Message,
    },
    ServerCreated {
        server: Server,
    },
    /// Sent to the user that just joined, with everything needed to show it.
    ServerJoined {
        server: Server,
        channels: Vec<Channel>,
    },
    /// A server's settings changed (its name or verification level). Sent
    /// to every member of the server so their view stays in sync.
    ServerUpdated {
        server_id: Uuid,
        server: Server,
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
    /// A new conversation message (DM or group chat). Sent to every connected
    /// socket of the conversation's members.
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
    /// A member was banned: removed from the server and unable to rejoin by
    /// any invite. Sent to every member of the server.
    MemberBanned {
        server_id: Uuid,
        user_id: Uuid,
    },
    /// A member's ban was lifted; they may join again. Sent to every member
    /// of the server.
    MemberUnbanned {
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
    /// The server's onboarding questions changed. Sent to every member of
    /// the server so clients refresh their onboarding screen.
    OnboardingUpdated {
        server_id: Uuid,
    },
    /// The stage state of a stage channel changed: who is on stage, who has
    /// their hand raised, and the current topic. Sent to every member who can
    /// view the channel (ticket #11).
    StageState {
        server_id: Uuid,
        channel_id: Uuid,
        state: StageState,
    },
}

/// The live state of a stage channel (ticket #11).
///
/// Speakers publish audio; audience members only listen. The server is the
/// source of truth: a member who is not in `speakers` cannot publish, even if
/// their client is told to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageState {
    pub channel_id: Uuid,
    /// The members on stage, in the order they were invited.
    pub speakers: Vec<Uuid>,
    /// The audience members with a raised hand, oldest first.
    pub raised_hands: Vec<Uuid>,
    /// The topic the stage is running with, once started.
    pub topic: Option<String>,
    /// Whether the stage is currently started.
    pub started: bool,
}

/// Inviting a member on stage or moving them back to the audience.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageSpeakerRequest {
    pub user_id: Uuid,
    /// `true` invites the member on stage, `false` moves them back.
    pub speak: bool,
}

/// Starting or ending the stage with a topic.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageStartRequest {
    /// The topic of the talk, 1-200 characters.
    pub topic: String,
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
