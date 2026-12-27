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
}

/// A member of a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub user_id: Uuid,
    pub username: String,
    pub joined_at: i64,
}

/// Everything the client needs to show one server: its metadata, channels and
/// members. Returned by the server-detail and join endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDetail {
    pub server: Server,
    pub channels: Vec<Channel>,
    pub members: Vec<Member>,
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
