//! Everything that talks to the server: a small REST client, a WebSocket
//! reader that reconnects, and a background task that glues them together and
//! pushes [`Event`]s to the UI thread.
//!
//! The UI thread never blocks on the network. It sends [`Command`]s and drains
//! [`Event`]s; the background task owns the HTTP client and the socket.

use carbonis_protocol::{
    invite_code_from_input, Activity, Attachment, AuditLogResponse, AuthResponse, Channel,
    ChannelFollow, ChannelKind, ChannelOverride, ClientEvent, CompleteOnboardingRequest,
    Conversation, ConversationMessage, ConversationMessagesResponse, CreateChannelRequest,
    CreateEventRequest, CreateForumPostRequest, CreateForumTagRequest,
    CreateOnboardingQuestionRequest, CreateRoleRequest, CreateServerRequest, CreateThreadRequest,
    ErrorBody, FollowChannelRequest, ForumPost, ForumPostsResponse, ForumTag, ForumTagsResponse,
    Invite, InvokeCommandRequest, LoginRequest, Message, MessagesResponse, ModerationRequest,
    MoveRoleRequest, OnboardingStatus, Permissions, RegisterRequest, Role, RunningActivity,
    ScheduledEvent, SearchHit, SendMessageRequest, Server, ServerDetail, ServerEvent,
    SetChannelOverridesRequest, SetInterestRequest, SetMemberRolesRequest, SlashCommand,
    StageSpeakerRequest, StageStartRequest, StageState, StartDmRequest, Thread, ThreadsResponse,
    TimeoutMemberRequest, UpdateEventRequest, UpdateRoleRequest, UpdateServerRequest,
    UpdateVerificationRequest, UpdateWelcomeRequest, User, VerificationLevel, VoiceChannelMembers,
    VoiceTokenResponse, WelcomeScreen,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite;
use uuid::Uuid;

use crate::config::Session;

/// UI -> background.
#[derive(Debug)]
pub enum Command {
    /// Validate a stored token on startup.
    Restore {
        server_url: String,
        token: String,
    },
    Register {
        server_url: String,
        email: String,
        password: String,
        username: Option<String>,
    },
    Login {
        server_url: String,
        email: String,
        password: String,
    },
    Logout,
    RefreshServers,
    OpenServer {
        server_id: Uuid,
    },
    /// Re-fetch a server's detail (channel list) without disturbing the open
    /// channel, e.g. after overrides or roles changed (ticket #44).
    RefreshServerDetail {
        server_id: Uuid,
    },
    SelectChannel {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// The slash commands usable in a channel.
    LoadCommands {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Run a slash command and wait for the bot's answer.
    Invoke {
        server_id: Uuid,
        channel_id: Uuid,
        request: InvokeCommandRequest,
    },
    SendMessage {
        server_id: Uuid,
        channel_id: Uuid,
        content: String,
        /// The message this one replies to, if any.
        reply_to: Option<i64>,
        /// Ids of files already uploaded to the channel that should be
        /// attached to this message (ticket #21).
        attachment_ids: Vec<Uuid>,
    },
    /// Upload one file to a channel so it can be attached to a message. The
    /// file is read from `path` on disk and sent as multipart/form-data; the
    /// server answers with the stored attachment's metadata.
    UploadAttachment {
        server_id: Uuid,
        channel_id: Uuid,
        path: std::path::PathBuf,
    },
    /// Download an attachment's bytes and decode them to RGBA so the UI can
    /// show an inline image preview (ticket #21).
    FetchAttachmentImage {
        id: Uuid,
    },
    /// Set the signed-in user's profile picture from a file on disk (ticket
    /// #69). The server checks the format and the size and refuses otherwise.
    UploadAvatar {
        path: std::path::PathBuf,
    },
    /// Remove the signed-in user's profile picture (ticket #69).
    RemoveAvatar,
    /// Set a server's icon from a file on disk. Only the owner may (ticket #69).
    UploadServerIcon {
        server_id: Uuid,
        path: std::path::PathBuf,
    },
    /// Remove a server's icon (ticket #69).
    RemoveServerIcon {
        server_id: Uuid,
    },
    /// Download a profile picture or server icon by its URL path and decode it
    /// to RGBA, so the UI can show it in place of the initials (ticket #69).
    FetchPicture {
        url: String,
    },
    /// Download an attachment's bytes and save them to `path`, which the UI
    /// picked with a native save dialog (ticket #21).
    DownloadAttachment {
        id: Uuid,
        filename: String,
        path: std::path::PathBuf,
    },
    LoadOlder {
        server_id: Uuid,
        channel_id: Uuid,
        before: i64,
    },
    CreateServer {
        name: String,
    },
    CreateChannel {
        server_id: Uuid,
        name: String,
        /// Text, voice, announcement or forum.
        kind: ChannelKind,
    },
    /// Copy new announcements of `source_channel_id` into a channel of
    /// `target_server_id`.
    FollowChannel {
        source_server_id: Uuid,
        source_channel_id: Uuid,
        target_server_id: Uuid,
        target_channel_id: Uuid,
    },
    /// Stop copying an announcement channel.
    UnfollowChannel {
        source_server_id: Uuid,
        source_channel_id: Uuid,
        target_server_id: Uuid,
        target_channel_id: Uuid,
    },
    /// The channels an announcement channel is followed into.
    LoadFollows {
        source_server_id: Uuid,
        source_channel_id: Uuid,
    },
    /// Load the channels of a server other than the current one, for the
    /// follow dialog's target picker.
    LoadServerChannels {
        server_id: Uuid,
    },
    /// The posts of a forum channel, in the given order (ticket #59).
    LoadPosts {
        server_id: Uuid,
        channel_id: Uuid,
        sort: carbonis_protocol::PostSort,
    },
    CreatePost {
        server_id: Uuid,
        channel_id: Uuid,
        title: String,
        content: String,
        /// The channel's tags picked for the post (ticket #60).
        tag_ids: Vec<Uuid>,
    },
    /// The tags a forum channel offers (ticket #60).
    LoadTags {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Add a tag to a forum channel. Needs Manage Channels (ticket #60).
    CreateTag {
        server_id: Uuid,
        channel_id: Uuid,
        name: String,
    },
    /// Delete a forum tag; it leaves every post (ticket #60).
    DeleteTag {
        server_id: Uuid,
        channel_id: Uuid,
        tag_id: Uuid,
    },
    /// The replies of one forum post, oldest first (ticket #58).
    LoadPostReplies {
        server_id: Uuid,
        channel_id: Uuid,
        post_id: Uuid,
    },
    /// Post a reply inside a forum post (ticket #58). The reply arrives live
    /// through the socket, so a successful send needs no event.
    SendPostReply {
        server_id: Uuid,
        channel_id: Uuid,
        post_id: Uuid,
        content: String,
    },
    /// The threads of a channel, newest activity first (ticket #20).
    LoadThreads {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Start a thread from a message (ticket #20).
    CreateThread {
        server_id: Uuid,
        channel_id: Uuid,
        parent_message_id: i64,
        title: String,
    },
    /// Load the messages of a thread, oldest first (ticket #20).
    LoadThreadMessages {
        thread_id: Uuid,
    },
    /// Send a message in a thread; it arrives over the WebSocket (ticket
    /// #20).
    SendThreadMessage {
        thread_id: Uuid,
        content: String,
    },
    CreateInvite {
        server_id: Uuid,
    },
    JoinInvite {
        input: String,
    },
    /// Reload the current server's roles.
    LoadRoles {
        server_id: Uuid,
    },
    CreateRole {
        server_id: Uuid,
        name: String,
        permissions: u64,
        position: Option<i64>,
    },
    UpdateRole {
        server_id: Uuid,
        role_id: Uuid,
        name: String,
        permissions: u64,
        position: i64,
    },
    /// Move a role one step up (`true`) or down (`false`) the list.
    MoveRole {
        server_id: Uuid,
        role_id: Uuid,
        up: bool,
    },
    DeleteRole {
        server_id: Uuid,
        role_id: Uuid,
    },
    /// Replace the roles assigned to one member.
    SetMemberRoles {
        server_id: Uuid,
        user_id: Uuid,
        role_ids: Vec<Uuid>,
    },
    /// Load the per-channel permission overrides of one channel (ticket #43).
    LoadChannelOverrides {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Replace the per-channel permission overrides of one channel (ticket #43).
    SaveChannelOverrides {
        server_id: Uuid,
        channel_id: Uuid,
        overrides: Vec<ChannelOverride>,
    },
    /// Time out a member for `duration_secs`.
    TimeoutMember {
        server_id: Uuid,
        user_id: Uuid,
        duration_secs: i64,
        reason: Option<String>,
    },
    /// End a member's timeout early.
    RemoveTimeout {
        server_id: Uuid,
        user_id: Uuid,
        reason: Option<String>,
    },
    /// Load a page of the audit log: the newest, or the entries before
    /// `before`.
    LoadAuditLog {
        server_id: Uuid,
        before: Option<i64>,
    },
    /// Fetch the server's welcome screen as the caller sees it.
    LoadWelcome {
        server_id: Uuid,
    },
    /// Replace the server's welcome screen.
    SaveWelcome {
        server_id: Uuid,
        request: UpdateWelcomeRequest,
    },
    /// Do not show the welcome screen to the caller again.
    DismissWelcome {
        server_id: Uuid,
    },
    /// Rename the server.
    RenameServer {
        server_id: Uuid,
        name: String,
    },
    /// Change the server's verification level: the level new members must
    /// meet before they may post.
    UpdateVerification {
        server_id: Uuid,
        level: VerificationLevel,
        /// How old the account / membership must be, in seconds. Only used
        /// when `level` is not [`VerificationLevel::None`].
        duration_secs: i64,
    },
    /// Add or remove the caller's reaction to a message.
    ToggleReaction {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
        emoji: String,
        /// `true` to add the reaction, `false` to remove it.
        add: bool,
    },
    /// The server's upcoming events, soonest first.
    LoadEvents {
        server_id: Uuid,
    },
    /// Create a scheduled event.
    CreateEvent {
        server_id: Uuid,
        request: CreateEventRequest,
    },
    /// Edit a scheduled event.
    UpdateEvent {
        server_id: Uuid,
        event_id: Uuid,
        request: UpdateEventRequest,
    },
    /// Cancel a scheduled event.
    CancelEvent {
        server_id: Uuid,
        event_id: Uuid,
    },
    /// Mark or unmark the caller's interest in an event.
    SetEventInterest {
        server_id: Uuid,
        event_id: Uuid,
        interested: bool,
    },

    // ------------------------------------------------------------------
    // member onboarding
    // ------------------------------------------------------------------
    /// The onboarding of a server as the caller sees it: the questions and
    /// whether the caller has completed them.
    LoadOnboarding {
        server_id: Uuid,
    },
    /// Create an onboarding question (needs MANAGE_ROLES).
    CreateOnboardingQuestion {
        server_id: Uuid,
        request: CreateOnboardingQuestionRequest,
    },
    /// Delete an onboarding question (needs MANAGE_ROLES).
    DeleteOnboardingQuestion {
        server_id: Uuid,
        question_id: Uuid,
    },
    /// Answer the onboarding questions and receive the chosen roles.
    CompleteOnboarding {
        server_id: Uuid,
        request: CompleteOnboardingRequest,
    },

    /// Full-text search over the messages the caller may see (ticket #6).
    SearchMessages {
        query: String,
    },
    /// Open a channel around a specific message, for jumping to a search
    /// result (ticket #6).
    JumpToMessage {
        server_id: Uuid,
        channel_id: Uuid,
        message_id: i64,
    },
    /// Request a voice access token for a voice channel. The server checks
    /// join permission before issuing it (NFR-2).
    VoiceToken {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Load the live state of a stage channel (ticket #11).
    /// Who is connected to the server's voice channels.
    LoadVoiceMembers {
        server_id: Uuid,
    },
    LoadStage {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Raise or lower the caller's hand in a stage channel (ticket #11).
    SetStageHand {
        server_id: Uuid,
        channel_id: Uuid,
        raised: bool,
    },
    /// Invite a member on stage or move them back to the audience (ticket #11).
    SetStageSpeaker {
        server_id: Uuid,
        channel_id: Uuid,
        user_id: Uuid,
        speak: bool,
    },
    /// Start the stage with a topic (ticket #11).
    StartStage {
        server_id: Uuid,
        channel_id: Uuid,
        topic: String,
    },
    /// End the stage (ticket #11).
    EndStage {
        server_id: Uuid,
        channel_id: Uuid,
    },
    /// Start (or reuse) the direct-message conversation with `user_id` and
    /// open it (ticket #47).
    StartDm {
        user_id: Uuid,
    },
    /// Load the caller's direct-message conversations for the sidebar list
    /// (ticket #48).
    LoadConversations,
    /// Load the message history of a conversation, newest page first.
    OpenConversation {
        conversation_id: Uuid,
    },
    /// Send a message in a conversation (DM or group chat).
    SendDmMessage {
        conversation_id: Uuid,
        content: String,
    },
    /// The Activities registered on the server, so the UI can offer them in a
    /// channel (ticket #17).
    ListActivities,
    /// The Activities currently running in a channel, with their
    /// participants (ticket #17).
    ListChannelActivities {
        channel_id: Uuid,
    },
    /// Start or join an Activity in a channel. The server checks that the
    /// caller may view the channel before adding them as a participant
    /// (NFR-2).
    JoinActivity {
        channel_id: Uuid,
        activity_id: Uuid,
    },
    /// Leave an Activity running in a channel.
    LeaveActivity {
        channel_id: Uuid,
        activity_id: Uuid,
    },
    /// Send a message to the other participants of an Activity. The server
    /// relays it over the WebSocket to the Activity's participants.
    SendActivityMessage {
        channel_id: Uuid,
        activity_id: Uuid,
        payload: serde_json::Value,
    },
}

/// Background -> UI.
#[derive(Debug)]
pub enum Event {
    /// A page of a server's audit log; `before` is the cursor it was asked
    /// with.
    AuditLog {
        server_id: Uuid,
        before: Option<i64>,
        page: AuditLogResponse,
    },
    Welcome(WelcomeScreen),
    WelcomeSaved(WelcomeScreen),
    Authenticated {
        user: User,
        token: String,
        server_url: String,
    },
    AuthFailed(String),
    Servers(Vec<Server>),
    ServerDetail(ServerDetail),
    /// A re-fetch of the open server's detail (ticket #44): the channel list
    /// may have changed because overrides or roles changed.
    ServerDetailRefreshed(ServerDetail),
    /// A page of the current channel. `prepend` means older history
    /// (pagination); otherwise it is the latest page or a catch-up.
    Messages {
        channel_id: Uuid,
        messages: Vec<Message>,
        has_more: bool,
        prepend: bool,
    },
    Live(ServerEvent),
    /// The slash commands of a channel, or why they cannot be run there.
    Commands {
        channel_id: Uuid,
        result: Result<Vec<SlashCommand>, String>,
    },
    /// A slash command ended: the bot's reply was posted, or `error` says why
    /// not.
    CommandFinished {
        name: String,
        error: Option<String>,
    },
    /// The posts of a forum channel, newest first.
    Posts {
        channel_id: Uuid,
        posts: Vec<ForumPost>,
    },
    /// The caller's new post was stored.
    PostCreated(ForumPost),
    /// The replies of one forum post, oldest first (ticket #58).
    PostReplies {
        post_id: Uuid,
        messages: Vec<Message>,
    },
    /// The caller's new post was refused; the draft is kept.
    PostFailed(String),
    /// The tags of a forum channel, by name (ticket #60).
    Tags {
        channel_id: Uuid,
        tags: Vec<ForumTag>,
    },
    /// A tag was added to a forum channel (ticket #60).
    TagCreated(ForumTag),
    /// A tag was deleted from a forum channel and from its posts (ticket #60).
    TagDeleted {
        channel_id: Uuid,
        tag_id: Uuid,
    },
    /// The threads of a channel, newest activity first (ticket #20).
    Threads {
        channel_id: Uuid,
        threads: Vec<Thread>,
    },
    /// A page of a thread's messages, oldest first (ticket #20).
    ThreadMessages {
        thread_id: Uuid,
        messages: Vec<Message>,
    },
    /// The socket just (re)connected; the UI should trigger a catch-up.
    WsReady,
    WsDisconnected,
    InviteCreated(Invite),
    /// The server's roles, ordered by position.
    Roles(Vec<Role>),
    /// The per-channel permission overrides of one channel (ticket #43).
    ChannelOverrides {
        channel_id: Uuid,
        overrides: Vec<ChannelOverride>,
    },
    /// The server's upcoming events, soonest first.
    Events(Vec<ScheduledEvent>),
    /// The server's onboarding questions and whether the caller completed them.
    Onboarding {
        server_id: Uuid,
        status: OnboardingStatus,
    },
    /// Message search results, newest first (ticket #6).
    SearchResults(Vec<SearchHit>),
    /// A window of messages centred on a target, for jumping to a search
    /// result (ticket #6). Replaces the current channel's message list.
    MessagesAround {
        channel_id: Uuid,
        messages: Vec<Message>,
        has_more: bool,
        target: i64,
    },
    /// The channels an announcement channel is followed into.
    Follows(Vec<ChannelFollow>),
    /// The channels of a server loaded for the follow dialog's target picker.
    ServerChannels {
        server_id: Uuid,
        channels: Vec<Channel>,
    },
    /// A voice access token for the requested channel, ready to connect.
    /// `can_publish` says whether the token allows publishing audio; a stage
    /// audience member gets false and connects listen-only (ticket #11).
    VoiceTokenReady {
        channel_id: Uuid,
        url: String,
        token: String,
        can_publish: bool,
        /// Whether the token allows publishing webcam video (ticket #9).
        can_publish_video: bool,
        /// Whether the user may share a screen here (ticket #28).
        can_stream: bool,
        /// The media backend the server chose for this join (ticket #10).
        media: crate::voice_cloudflare::VoiceMedia,
    },
    /// Who is connected to the server's voice channels.
    VoiceMembers {
        server_id: Uuid,
        channels: Vec<VoiceChannelMembers>,
    },
    /// The live state of a stage channel (ticket #11): speakers, raised
    /// hands and topic. Sent after loading and after every change.
    Stage(StageState),
    /// The direct-message conversation with another member was started (or
    /// reused); the UI should open it (ticket #47).
    DmOpened(Conversation),
    /// The caller's conversations, for the direct-messages list (ticket #48).
    Conversations(Vec<Conversation>),
    /// A page of a conversation's messages, oldest first. `prepend` means
    /// older history (pagination); otherwise it is the latest page or a
    /// catch-up after a reconnect (ticket #47).
    ConversationMessages {
        conversation_id: Uuid,
        messages: Vec<ConversationMessage>,
        prepend: bool,
    },
    /// A file upload finished; the attachment is ready to be attached to a
    /// message in `channel_id` (ticket #21). The channel id lets the UI drop
    /// the result when the user has since switched channels, so a file picked
    /// in one channel never rides into another channel's composer.
    AttachmentUploaded(Uuid, Attachment),
    /// An attachment's image was downloaded and decoded to RGBA, ready to be
    /// shown as an inline preview (ticket #21).
    AttachmentImage {
        id: Uuid,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// An attachment's preview download failed, so it can be requested again.
    AttachmentImageFailed(Uuid),
    /// A profile picture or server icon was downloaded and decoded to RGBA
    /// (ticket #69). `url` is the path it was fetched from.
    PictureImage {
        url: String,
        rgba: Vec<u8>,
        width: u32,
        height: u32,
    },
    /// An attachment was downloaded and saved to disk (ticket #21).
    AttachmentDownloaded(String),
    /// The Activities registered on the server (ticket #17).
    Activities(Vec<Activity>),
    /// The Activities currently running in a channel, with their
    /// participants (ticket #17).
    RunningActivities {
        channel_id: Uuid,
        activities: Vec<RunningActivity>,
    },
    Error(String),
    LoggedOut,
}

/// Handle the UI keeps to send commands.
pub struct NetHandle {
    pub cmd_tx: mpsc::Sender<Command>,
}

impl NetHandle {
    pub fn send(&self, cmd: Command) {
        // If the background task is gone, dropping is the best we can do.
        let _ = self.cmd_tx.try_send(cmd);
    }
}

/// Spawn the background task onto `handle` (a running Tokio runtime). Returns
/// a handle for sending commands and the receiver for events.
///
/// `ctx` is used to wake the UI whenever an event is produced.
pub fn spawn(
    ctx: egui::Context,
    initial: Session,
    handle: tokio::runtime::Handle,
) -> (NetHandle, mpsc::UnboundedReceiver<Event>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(64);
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<Event>();

    // The WebSocket reader watches this: Some((base_url, token)) connects,
    // None stops it.
    let (ws_control_tx, ws_control_rx) = watch::channel::<Option<(String, String)>>(None);

    handle.spawn(background(
        ctx.clone(),
        initial.clone(),
        cmd_rx,
        evt_tx.clone(),
        ws_control_tx,
        ws_control_rx,
    ));

    // If we have a stored token, queue a restore right away. The channel
    // buffers it until the background task starts reading.
    if let Some(token) = initial.active_token().map(str::to_string) {
        let _ = cmd_tx.try_send(Command::Restore {
            server_url: initial.active_url(),
            token,
        });
    }

    (NetHandle { cmd_tx }, evt_rx)
}

// ---------------------------------------------------------------------------
// background task
// ---------------------------------------------------------------------------

struct State {
    http: reqwest::Client,
    base_url: String,
    token: Option<String>,
    current_server: Option<Uuid>,
    current_channel: Option<Uuid>,
    /// Highest message id seen in the current channel, for catch-up.
    last_message_id: i64,
    /// The conversation currently open in the UI, if any (ticket #47).
    current_conversation: Option<Uuid>,
    /// Highest message id seen in the current conversation, for catch-up.
    last_dm_message_id: i64,
}

#[allow(clippy::too_many_arguments)]
async fn background(
    ctx: egui::Context,
    initial: Session,
    mut cmd_rx: mpsc::Receiver<Command>,
    evt_tx: mpsc::UnboundedSender<Event>,
    ws_control_tx: watch::Sender<Option<(String, String)>>,
    ws_control_rx: watch::Receiver<Option<(String, String)>>,
) {
    // Keep-alive notices a connection that died silently (the computer slept,
    // the network changed); without it a request on one could hang for good.
    let http = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(std::time::Duration::from_secs(15))
        .tcp_keepalive_interval(std::time::Duration::from_secs(5))
        .tcp_keepalive_retries(3u32)
        .build()
        .expect("build HTTP client");
    let mut state = State {
        http,
        base_url: initial.active_url(),
        token: None,
        current_server: None,
        current_channel: None,
        last_message_id: 0,
        current_conversation: None,
        last_dm_message_id: 0,
    };

    // Events coming from the WebSocket reader task.
    let (ws_evt_tx, mut ws_evt_rx) = mpsc::unbounded_channel::<WsEvent>();
    // Frames the UI sends over the WebSocket (Activity join/leave/message).
    // The reader task forwards them to the server (ticket #17).
    let (frame_tx, frame_rx) = mpsc::unbounded_channel::<ClientEvent>();
    tokio::spawn(ws_reader(ws_control_rx, ws_evt_tx, frame_rx));

    let send = |evt: Event| {
        let _ = evt_tx.send(evt);
        ctx.request_repaint();
    };

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                handle_command(&mut state, cmd, &evt_tx, &ws_control_tx, &frame_tx, &ctx).await;
            }
            ws = ws_evt_rx.recv() => {
                let Some(ws) = ws else { break };
                match ws {
                    WsEvent::Ready => {
                        send(Event::WsReady);
                        // Catch up on whatever we missed in the current channel.
                        if let (Some(server_id), Some(channel_id)) =
                            (state.current_server, state.current_channel)
                        {
                            catch_up(&state, server_id, channel_id, &evt_tx, &ctx).await;
                        }
                        // And in the open conversation, if any (ticket #47).
                        if let Some(conversation_id) = state.current_conversation {
                            catch_up_conversation(
                                &state,
                                conversation_id,
                                &evt_tx,
                                &ctx,
                            )
                            .await;
                        }
                    }
                    WsEvent::Event(event) => {
                        // Keep the catch-up watermark fresh from live events too.
                        if let ServerEvent::MessageCreated { channel_id, message, .. } = &*event {
                            if Some(*channel_id) == state.current_channel
                                && message.id > state.last_message_id
                            {
                                state.last_message_id = message.id;
                            }
                        }
                        if let ServerEvent::DmMessageCreated {
                            conversation_id,
                            message,
                        } = &*event
                        {
                            if Some(*conversation_id) == state.current_conversation
                                && message.id > state.last_dm_message_id
                            {
                                state.last_dm_message_id = message.id;
                            }
                        }
                        send(Event::Live(*event));
                    }
                    WsEvent::Disconnected => send(Event::WsDisconnected),
                }
            }
        }
    }
}

enum WsEvent {
    Ready,
    Event(Box<ServerEvent>),
    Disconnected,
}

/// Point the client at `server_url`. When that is a different server, the
/// connection to the previous one is stopped and the per-server state is
/// cleared, so nothing from the old server leaks into the new one. Signing in
/// to the same server again keeps the state.
fn use_server(
    state: &mut State,
    server_url: &str,
    ws_control_tx: &watch::Sender<Option<(String, String)>>,
) {
    if state.base_url == server_url {
        return;
    }
    let _ = ws_control_tx.send(None);
    state.base_url = server_url.to_string();
    state.token = None;
    state.current_server = None;
    state.current_channel = None;
    state.last_message_id = 0;
    state.current_conversation = None;
    state.last_dm_message_id = 0;
}

#[allow(clippy::too_many_arguments)]
async fn handle_command(
    state: &mut State,
    cmd: Command,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ws_control_tx: &watch::Sender<Option<(String, String)>>,
    frame_tx: &mpsc::UnboundedSender<ClientEvent>,
    ctx: &egui::Context,
) {
    let send = |evt: Event| {
        let _ = evt_tx.send(evt);
        ctx.request_repaint();
    };

    match cmd {
        Command::Restore { server_url, token } => {
            use_server(state, &server_url, ws_control_tx);
            match validate_token(state, &token).await {
                Some(user) => {
                    state.token = Some(token.clone());
                    let _ = ws_control_tx.send(Some((server_url.clone(), token.clone())));
                    send(Event::Authenticated {
                        user,
                        token,
                        server_url,
                    });
                }
                None => send(Event::AuthFailed("session expired".into())),
            }
        }
        Command::Register {
            server_url,
            email,
            password,
            username,
        } => {
            use_server(state, &server_url, ws_control_tx);
            let body = RegisterRequest {
                email,
                password,
                username,
            };
            match post_json::<_, AuthResponse>(
                &state.http,
                &state.base_url,
                "/api/register",
                &body,
                None,
            )
            .await
            {
                Ok(auth) => finish_auth(state, auth, evt_tx, ws_control_tx, ctx).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::Login {
            server_url,
            email,
            password,
        } => {
            use_server(state, &server_url, ws_control_tx);
            let body = LoginRequest { email, password };
            match post_json::<_, AuthResponse>(
                &state.http,
                &state.base_url,
                "/api/login",
                &body,
                None,
            )
            .await
            {
                Ok(auth) => finish_auth(state, auth, evt_tx, ws_control_tx, ctx).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::Logout => {
            if let Some(token) = state.token.take() {
                let _ = post_json::<_, serde_json::Value>(
                    &state.http,
                    &state.base_url,
                    "/api/logout",
                    &serde_json::Value::Null,
                    Some(&token),
                )
                .await;
            }
            let _ = ws_control_tx.send(None);
            state.current_server = None;
            state.current_channel = None;
            state.last_message_id = 0;
            send(Event::LoggedOut);
        }
        Command::RefreshServers => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match get_json::<Vec<Server>>(
                &state.http,
                &state.base_url,
                "/api/servers",
                Some(&token),
            )
            .await
            {
                Ok(servers) => send(Event::Servers(servers)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::OpenServer { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            state.current_server = Some(server_id);
            state.current_channel = None;
            state.last_message_id = 0;
            let path = format!("/api/servers/{server_id}");
            match get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token)).await
            {
                Ok(detail) => send(Event::ServerDetail(detail)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::RefreshServerDetail { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            // Re-fetch the server's channel list without disturbing the open
            // channel (ticket #44): the UI decides what to do if the open
            // channel is no longer visible.
            let path = format!("/api/servers/{server_id}");
            match get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token)).await
            {
                Ok(detail) => send(Event::ServerDetailRefreshed(detail)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SelectChannel {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            state.current_server = Some(server_id);
            state.current_channel = Some(channel_id);
            state.last_message_id = 0;
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/messages");
            match get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => {
                    if let Some(last) = page.messages.last() {
                        state.last_message_id = last.id;
                    }
                    send(Event::Messages {
                        channel_id,
                        messages: page.messages,
                        has_more: page.has_more,
                        prepend: false,
                    });
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadOlder {
            server_id,
            channel_id,
            before,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages?before={before}&limit=50"
            );
            match get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::Messages {
                    channel_id,
                    messages: page.messages,
                    has_more: page.has_more,
                    prepend: true,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadCommands {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/commands");
            let result = get_json(&state.http, &state.base_url, &path, Some(&token)).await;
            send(Event::Commands { channel_id, result });
        }
        Command::Invoke {
            server_id,
            channel_id,
            request,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/commands");
            // The answer can take as long as the bot does, so wait for it
            // aside: other commands and live events keep flowing.
            let (http, base_url) = (state.http.clone(), state.base_url.clone());
            let (evt_tx, ctx) = (evt_tx.clone(), ctx.clone());
            tokio::spawn(async move {
                let result =
                    post_json::<_, Message>(&http, &base_url, &path, &request, Some(&token)).await;
                let _ = evt_tx.send(Event::CommandFinished {
                    name: request.name,
                    error: result.err(),
                });
                ctx.request_repaint();
            });
        }
        Command::SendMessage {
            server_id,
            channel_id,
            content,
            reply_to,
            attachment_ids,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SendMessageRequest {
                content,
                reply_to,
                attachment_ids,
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/messages");
            // The message comes back over the WebSocket; we only surface errors.
            match post_json::<_, Message>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(_) => {}
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::UploadAttachment {
            server_id,
            channel_id,
            path,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match upload_attachment_file(state, server_id, channel_id, &path, &token).await {
                Ok(attachment) => send(Event::AttachmentUploaded(channel_id, attachment)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::FetchAttachmentImage { id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match fetch_attachment_image(state, id, &token).await {
                Ok(Some((rgba, width, height))) => send(Event::AttachmentImage {
                    id,
                    rgba,
                    width,
                    height,
                }),
                // Not an image we can show: the file keeps only its download chip.
                Ok(None) => {}
                // The download failed: let a later message list load retry it.
                Err(e) => {
                    tracing::debug!("attachment preview {id} failed: {e}");
                    send(Event::AttachmentImageFailed(id));
                }
            }
        }
        Command::UploadAvatar { path } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            if let Err(e) =
                send_picture_file(state, reqwest::Method::PUT, "/api/me/avatar", &path, &token)
                    .await
            {
                send(Event::Error(e));
            }
        }
        Command::RemoveAvatar => {
            let Some(token) = state.token.clone() else {
                return;
            };
            if let Err(e) = delete_picture(state, "/api/me/avatar", &token).await {
                send(Event::Error(e));
            }
        }
        Command::UploadServerIcon { server_id, path } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let api_path = format!("/api/servers/{server_id}/icon");
            if let Err(e) =
                send_picture_file(state, reqwest::Method::PUT, &api_path, &path, &token).await
            {
                send(Event::Error(e));
            }
        }
        Command::RemoveServerIcon { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let api_path = format!("/api/servers/{server_id}/icon");
            if let Err(e) = delete_picture(state, &api_path, &token).await {
                send(Event::Error(e));
            }
        }
        Command::FetchPicture { url } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match fetch_decoded_image(state, &url, &token).await {
                Ok(Some((rgba, width, height))) => send(Event::PictureImage {
                    url,
                    rgba,
                    width,
                    height,
                }),
                // Not a picture we can show: the initials stay.
                Ok(None) => {}
                Err(e) => tracing::debug!("picture {url} failed: {e}"),
            }
        }
        Command::DownloadAttachment { id, filename, path } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match download_attachment_file(state, id, &path, &token).await {
                Ok(()) => send(Event::AttachmentDownloaded(filename)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadPosts {
            server_id,
            channel_id,
            sort,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let sort = match sort {
                carbonis_protocol::PostSort::LatestActivity => "latest_activity",
                carbonis_protocol::PostSort::Newest => "newest",
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/posts?sort={sort}");
            match get_json::<ForumPostsResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::Posts {
                    channel_id,
                    posts: page.posts,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadTags {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/tags");
            match get_json::<ForumTagsResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::Tags {
                    channel_id,
                    tags: page.tags,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateTag {
            server_id,
            channel_id,
            name,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateForumTagRequest { name };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/tags");
            match post_json::<_, ForumTag>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(tag) => send(Event::TagCreated(tag)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::DeleteTag {
            server_id,
            channel_id,
            tag_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/tags/{tag_id}");
            match delete_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(()) => send(Event::TagDeleted { channel_id, tag_id }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreatePost {
            server_id,
            channel_id,
            title,
            content,
            tag_ids,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateForumPostRequest {
                title,
                content,
                tag_ids,
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/posts");
            match post_json::<_, ForumPost>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                Ok(post) => send(Event::PostCreated(post)),
                Err(e) => send(Event::PostFailed(e)),
            }
        }
        Command::LoadPostReplies {
            server_id,
            channel_id,
            post_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path =
                format!("/api/servers/{server_id}/channels/{channel_id}/posts/{post_id}/messages");
            match get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::PostReplies {
                    post_id,
                    messages: page.messages,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SendPostReply {
            server_id,
            channel_id,
            post_id,
            content,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            // The title is only meaningful for a new post; a reply carries
            // just its text.
            let body = CreateForumPostRequest {
                title: String::new(),
                content,
                tag_ids: Vec::new(),
            };
            let path =
                format!("/api/servers/{server_id}/channels/{channel_id}/posts/{post_id}/messages");
            match post_json::<_, serde::de::IgnoredAny>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                // The reply itself arrives over the WebSocket, so a successful
                // send needs no event.
                Ok(_) => {}
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadThreads {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/threads");
            match get_json::<ThreadsResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::Threads {
                    channel_id,
                    threads: page.threads,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateThread {
            server_id,
            channel_id,
            parent_message_id,
            title,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateThreadRequest {
                parent_message_id,
                title,
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/threads");
            match post_json::<_, Thread>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                // The thread arrives over the WebSocket like every other
                // live event; only errors are surfaced here.
                Ok(_) => {}
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadThreadMessages { thread_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/threads/{thread_id}/messages");
            match get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => send(Event::ThreadMessages {
                    thread_id,
                    messages: page.messages,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SendThreadMessage { thread_id, content } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SendMessageRequest {
                content,
                reply_to: None,
                attachment_ids: Vec::new(),
            };
            let path = format!("/api/threads/{thread_id}/messages");
            // The message comes back over the WebSocket; we only surface errors.
            match post_json::<_, Message>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(_) => {}
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateServer { name } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateServerRequest { name };
            match post_json::<_, Server>(
                &state.http,
                &state.base_url,
                "/api/servers",
                &body,
                Some(&token),
            )
            .await
            {
                Ok(server) => {
                    state.current_server = Some(server.id);
                    state.current_channel = None;
                    state.last_message_id = 0;
                    let path = format!("/api/servers/{}", server.id);
                    match get_json::<ServerDetail>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        Ok(detail) => send(Event::ServerDetail(detail)),
                        Err(e) => send(Event::Error(e)),
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateChannel {
            server_id,
            name,
            kind,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateChannelRequest {
                name,
                kind: Some(kind),
            };
            let path = format!("/api/servers/{server_id}/channels");
            match post_json::<_, Channel>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(_) => {
                    // Refresh the server so the new channel shows up.
                    let path = format!("/api/servers/{server_id}");
                    if let Ok(detail) =
                        get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::ServerDetail(detail));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::FollowChannel {
            source_server_id,
            source_channel_id,
            target_server_id,
            target_channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = FollowChannelRequest {
                server_id: target_server_id,
                channel_id: target_channel_id,
            };
            let path =
                format!("/api/servers/{source_server_id}/channels/{source_channel_id}/follow");
            match post_json::<_, ChannelFollow>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                Ok(_) => {
                    // Show the updated list of follows.
                    let path = format!(
                        "/api/servers/{source_server_id}/channels/{source_channel_id}/follows"
                    );
                    if let Ok(follows) = get_json::<Vec<ChannelFollow>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Follows(follows));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::UnfollowChannel {
            source_server_id,
            source_channel_id,
            target_server_id,
            target_channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!(
                "/api/servers/{source_server_id}/channels/{source_channel_id}/follow/\
                 {target_server_id}/{target_channel_id}"
            );
            match delete_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(_) => {
                    let path = format!(
                        "/api/servers/{source_server_id}/channels/{source_channel_id}/follows"
                    );
                    if let Ok(follows) = get_json::<Vec<ChannelFollow>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Follows(follows));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadFollows {
            source_server_id,
            source_channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path =
                format!("/api/servers/{source_server_id}/channels/{source_channel_id}/follows");
            match get_json::<Vec<ChannelFollow>>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(follows) => send(Event::Follows(follows)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadServerChannels { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}");
            match get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token)).await
            {
                Ok(detail) => send(Event::ServerChannels {
                    server_id,
                    channels: detail.channels,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateInvite { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/invites");
            match post_json::<_, Invite>(
                &state.http,
                &state.base_url,
                &path,
                &serde_json::Value::Null,
                Some(&token),
            )
            .await
            {
                Ok(invite) => send(Event::InviteCreated(invite)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::JoinInvite { input } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let code = invite_code_from_input(&input);
            let path = format!("/api/invites/{code}/join");
            match post_json::<_, ServerDetail>(
                &state.http,
                &state.base_url,
                &path,
                &serde_json::Value::Null,
                Some(&token),
            )
            .await
            {
                Ok(detail) => {
                    state.current_server = Some(detail.server.id);
                    state.current_channel = None;
                    state.last_message_id = 0;
                    send(Event::ServerDetail(detail));
                }
                Err(e) => send(Event::Error(e)),
            }
        }

        // -------------------------------------------------------------------
        // roles
        // -------------------------------------------------------------------
        Command::LoadRoles { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/roles");
            match get_json::<Vec<Role>>(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(roles) => send(Event::Roles(roles)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateRole {
            server_id,
            name,
            permissions,
            position,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = CreateRoleRequest {
                name,
                permissions: Some(Permissions(permissions)),
                position,
            };
            let path = format!("/api/servers/{server_id}/roles");
            match post_json::<_, Role>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(_) => {
                    // The WebSocket tells everyone, including us; reload so the
                    // list is authoritative.
                    let path = format!("/api/servers/{server_id}/roles");
                    if let Ok(roles) =
                        get_json::<Vec<Role>>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::Roles(roles));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::UpdateRole {
            server_id,
            role_id,
            name,
            permissions,
            position,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = UpdateRoleRequest {
                name: Some(name),
                permissions: Some(Permissions(permissions)),
                position: Some(position),
            };
            let path = format!("/api/servers/{server_id}/roles/{role_id}");
            match patch_json::<_, Role>(&state.http, &state.base_url, &path, &body, Some(&token))
                .await
            {
                Ok(_) => {
                    let path = format!("/api/servers/{server_id}/roles");
                    if let Ok(roles) =
                        get_json::<Vec<Role>>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::Roles(roles));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::MoveRole {
            server_id,
            role_id,
            up,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = MoveRoleRequest { up };
            let path = format!("/api/servers/{server_id}/roles/{role_id}/move");
            match post_json::<_, Vec<Role>>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                Ok(roles) => send(Event::Roles(roles)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::DeleteRole { server_id, role_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/roles/{role_id}");
            match delete_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(()) => {
                    let path = format!("/api/servers/{server_id}/roles");
                    if let Ok(roles) =
                        get_json::<Vec<Role>>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::Roles(roles));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::ToggleReaction {
            server_id,
            channel_id,
            message_id,
            emoji,
            add,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages/{message_id}/reactions/{}",
                urlencode(&emoji)
            );
            let result = if add {
                put_json::<_, ()>(
                    &state.http,
                    &state.base_url,
                    &path,
                    &serde_json::Value::Null,
                    Some(&token),
                )
                .await
            } else {
                delete_json(&state.http, &state.base_url, &path, Some(&token)).await
            };
            if let Err(e) = result {
                send(Event::Error(e));
            }
        }
        Command::SetMemberRoles {
            server_id,
            user_id,
            role_ids,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SetMemberRolesRequest { role_ids };
            let path = format!("/api/servers/{server_id}/members/{user_id}/roles");
            match put_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => {
                    // Reload the whole server so member lists and roles agree.
                    // Use the refresh event so the open channel stays open
                    // (ticket #42); only a full open resets to the first one.
                    let path = format!("/api/servers/{server_id}");
                    if let Ok(detail) =
                        get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::ServerDetailRefreshed(detail));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }

        // -------------------------------------------------------------------
        // channel role overrides (ticket #43)
        // -------------------------------------------------------------------
        Command::LoadChannelOverrides {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/overrides");
            match get_json::<Vec<ChannelOverride>>(
                &state.http,
                &state.base_url,
                &path,
                Some(&token),
            )
            .await
            {
                Ok(overrides) => send(Event::ChannelOverrides {
                    channel_id,
                    overrides,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SaveChannelOverrides {
            server_id,
            channel_id,
            overrides,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SetChannelOverridesRequest { overrides };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/overrides");
            match put_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => {
                    // The WebSocket tells everyone, including us; reload so the
                    // editor shows what is actually stored.
                    let path = format!("/api/servers/{server_id}/channels/{channel_id}/overrides");
                    if let Ok(overrides) = get_json::<Vec<ChannelOverride>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::ChannelOverrides {
                            channel_id,
                            overrides,
                        });
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }

        // -------------------------------------------------------------------
        // moderation: timeouts
        // -------------------------------------------------------------------
        Command::TimeoutMember {
            server_id,
            user_id,
            duration_secs,
            reason,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = TimeoutMemberRequest {
                duration_secs,
                reason,
            };
            let path = format!("/api/servers/{server_id}/members/{user_id}/timeout");
            // The new expiry reaches everyone over the WebSocket, so the
            // member list updates itself; only errors need surfacing here.
            if let Err(e) = post_json::<_, serde_json::Value>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                send(Event::Error(e));
            }
        }
        Command::RemoveTimeout {
            server_id,
            user_id,
            reason,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = ModerationRequest { reason };
            let path = format!("/api/servers/{server_id}/members/{user_id}/timeout");
            if let Err(e) = request_json::<_, serde_json::Value>(
                reqwest::Method::DELETE,
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                send(Event::Error(e));
            }
        }
        Command::LoadAuditLog { server_id, before } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let mut path = format!("/api/servers/{server_id}/audit-log");
            if let Some(before) = before {
                path.push_str(&format!("?before={before}"));
            }
            match get_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(page) => send(Event::AuditLog {
                    server_id,
                    before,
                    page,
                }),
                Err(e) => send(Event::Error(e)),
            }
        }

        // -------------------------------------------------------------------
        // server settings: name and verification level
        // -------------------------------------------------------------------
        Command::RenameServer { server_id, name } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = UpdateServerRequest { name };
            let path = format!("/api/servers/{server_id}");
            // The new name arrives as ServerUpdated, like the verification
            // level below.
            if let Err(e) =
                patch_json::<_, Server>(&state.http, &state.base_url, &path, &body, Some(&token))
                    .await
            {
                send(Event::Error(e));
            }
        }
        Command::UpdateVerification {
            server_id,
            level,
            duration_secs,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = UpdateVerificationRequest {
                level,
                duration_secs,
            };
            let path = format!("/api/servers/{server_id}/verification");
            // The updated server reaches everyone over the WebSocket
            // (ServerUpdated), so the UI refreshes itself; only errors need
            // surfacing here.
            if let Err(e) =
                put_json::<_, Server>(&state.http, &state.base_url, &path, &body, Some(&token))
                    .await
            {
                send(Event::Error(e));
            }
        }

        // -------------------------------------------------------------------
        // welcome screen
        // -------------------------------------------------------------------
        Command::LoadWelcome { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/welcome");
            match get_json::<WelcomeScreen>(&state.http, &state.base_url, &path, Some(&token)).await
            {
                Ok(screen) => send(Event::Welcome(screen)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SaveWelcome { server_id, request } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/welcome");
            match put_json::<_, WelcomeScreen>(
                &state.http,
                &state.base_url,
                &path,
                &request,
                Some(&token),
            )
            .await
            {
                Ok(screen) => send(Event::WelcomeSaved(screen)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::DismissWelcome { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/welcome/dismiss");
            if let Err(e) = post_json::<_, ()>(
                &state.http,
                &state.base_url,
                &path,
                &serde_json::Value::Null,
                Some(&token),
            )
            .await
            {
                send(Event::Error(e));
            }
        }

        // -------------------------------------------------------------------
        // scheduled events
        // -------------------------------------------------------------------
        Command::LoadEvents { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/events");
            match get_json::<Vec<ScheduledEvent>>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(events) => send(Event::Events(events)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateEvent { server_id, request } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/events");
            match post_json::<_, ScheduledEvent>(
                &state.http,
                &state.base_url,
                &path,
                &request,
                Some(&token),
            )
            .await
            {
                Ok(_) => {
                    // The WebSocket tells everyone, including us; reload so the
                    // list is authoritative.
                    if let Ok(events) = get_json::<Vec<ScheduledEvent>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Events(events));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::UpdateEvent {
            server_id,
            event_id,
            request,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/events/{event_id}");
            match patch_json::<_, ScheduledEvent>(
                &state.http,
                &state.base_url,
                &path,
                &request,
                Some(&token),
            )
            .await
            {
                Ok(_) => {
                    let path = format!("/api/servers/{server_id}/events");
                    if let Ok(events) = get_json::<Vec<ScheduledEvent>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Events(events));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CancelEvent {
            server_id,
            event_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/events/{event_id}");
            match delete_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(()) => {
                    let path = format!("/api/servers/{server_id}/events");
                    if let Ok(events) = get_json::<Vec<ScheduledEvent>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Events(events));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SetEventInterest {
            server_id,
            event_id,
            interested,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SetInterestRequest { interested };
            let path = format!("/api/servers/{server_id}/events/{event_id}/interest");
            match put_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => {
                    // The WebSocket tells everyone, including us; reload so the
                    // interest lists are authoritative.
                    let path = format!("/api/servers/{server_id}/events");
                    if let Ok(events) = get_json::<Vec<ScheduledEvent>>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Events(events));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        // -------------------------------------------------------------------
        // member onboarding
        // -------------------------------------------------------------------
        Command::LoadOnboarding { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/onboarding");
            match get_json::<OnboardingStatus>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(status) => send(Event::Onboarding { server_id, status }),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CreateOnboardingQuestion { server_id, request } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/onboarding");
            match post_json::<_, serde_json::Value>(
                &state.http,
                &state.base_url,
                &path,
                &request,
                Some(&token),
            )
            .await
            {
                Ok(_) => {
                    // The WebSocket tells everyone, including us; reload so the
                    // question list is authoritative.
                    if let Ok(status) = get_json::<OnboardingStatus>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Onboarding { server_id, status });
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::DeleteOnboardingQuestion {
            server_id,
            question_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/onboarding/{question_id}");
            match delete_json(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(()) => {
                    let path = format!("/api/servers/{server_id}/onboarding");
                    if let Ok(status) = get_json::<OnboardingStatus>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Onboarding { server_id, status });
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::CompleteOnboarding { server_id, request } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/onboarding/complete");
            match post_json::<_, serde_json::Value>(
                &state.http,
                &state.base_url,
                &path,
                &request,
                Some(&token),
            )
            .await
            {
                Ok(_) => {
                    // The new roles reach everyone over the WebSocket; reload
                    // the onboarding status and the server detail so the
                    // channels the roles unlock appear right away.
                    let path = format!("/api/servers/{server_id}/onboarding");
                    if let Ok(status) = get_json::<OnboardingStatus>(
                        &state.http,
                        &state.base_url,
                        &path,
                        Some(&token),
                    )
                    .await
                    {
                        send(Event::Onboarding { server_id, status });
                    }
                    let path = format!("/api/servers/{server_id}");
                    if let Ok(detail) =
                        get_json::<ServerDetail>(&state.http, &state.base_url, &path, Some(&token))
                            .await
                    {
                        send(Event::ServerDetailRefreshed(detail));
                    }
                }
                Err(e) => send(Event::Error(e)),
            }
        }

        Command::SearchMessages { query } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            // The query is percent-encoded so quotes, spaces and operators
            // travel safely; the server escapes it again for FTS5.
            let path = format!("/api/search?q={}&limit=50", urlencode(&query));
            match get_json::<Vec<SearchHit>>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(results) => send(Event::SearchResults(results)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::JumpToMessage {
            server_id,
            channel_id,
            message_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            // Make this the current channel so live events and catch-up target
            // it, then ask for a window of messages centred on the target so it
            // opens in context, however old it is.
            state.current_server = Some(server_id);
            state.current_channel = Some(channel_id);
            let path = format!(
                "/api/servers/{server_id}/channels/{channel_id}/messages?around={message_id}&limit=50"
            );
            match get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
                .await
            {
                Ok(page) => {
                    if let Some(last) = page.messages.last() {
                        state.last_message_id = last.id;
                    }
                    let _ = evt_tx.send(Event::MessagesAround {
                        channel_id,
                        messages: page.messages,
                        has_more: page.has_more,
                        target: message_id,
                    });
                    ctx.request_repaint();
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::VoiceToken {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/voice-token");
            match post_json::<_, VoiceTokenResponse>(
                &state.http,
                &state.base_url,
                &path,
                &serde_json::Value::Null,
                Some(&token),
            )
            .await
            {
                Ok(resp) => {
                    // The Cloudflare backend is reached through the server's
                    // relay with the member's own session token; its TURN
                    // credentials come with the answer. No Cloudflare secret
                    // is ever in the response.
                    let media = if resp.backend == "cloudflare" {
                        crate::voice_cloudflare::VoiceMedia::Cloudflare(
                            crate::voice_cloudflare::CloudflareLink {
                                base_url: state.base_url.clone(),
                                auth: token.clone(),
                                server_id,
                                channel_id,
                                ice_servers: resp.ice_servers,
                            },
                        )
                    } else {
                        crate::voice_cloudflare::VoiceMedia::LiveKit
                    };
                    send(Event::VoiceTokenReady {
                        channel_id,
                        url: resp.url,
                        token: resp.token,
                        can_publish: resp.can_publish,
                        can_publish_video: resp.can_publish_video,
                        can_stream: resp.can_stream,
                        media,
                    })
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadVoiceMembers { server_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            // On its own task: this repeats every few seconds, and a slow media
            // server must not hold up the user's other requests.
            let (http, base_url) = (state.http.clone(), state.base_url.clone());
            let (evt_tx, ctx) = (evt_tx.clone(), ctx.clone());
            tokio::spawn(async move {
                let path = format!("/api/servers/{server_id}/voice-members");
                // No error is shown: joining reports a media server that is
                // down, and an older server does not have this list.
                let channels = get_json(&http, &base_url, &path, Some(&token))
                    .await
                    .unwrap_or_else(|err| {
                        tracing::debug!(%err, "loading the voice members failed");
                        Vec::new()
                    });
                let _ = evt_tx.send(Event::VoiceMembers {
                    server_id,
                    channels,
                });
                ctx.request_repaint();
            });
        }
        Command::LoadStage {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage");
            match get_json::<StageState>(&state.http, &state.base_url, &path, Some(&token)).await {
                Ok(stage) => send(Event::Stage(stage)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SetStageHand {
            server_id,
            channel_id,
            raised,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage/hand");
            let body = serde_json::json!({ "raised": raised });
            match put_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => reload_stage(state, evt_tx, ctx, server_id, channel_id).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SetStageSpeaker {
            server_id,
            channel_id,
            user_id,
            speak,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage/speakers");
            let body = StageSpeakerRequest { user_id, speak };
            match put_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => reload_stage(state, evt_tx, ctx, server_id, channel_id).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::StartStage {
            server_id,
            channel_id,
            topic,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage/start");
            let body = StageStartRequest { topic };
            match post_json::<_, ()>(&state.http, &state.base_url, &path, &body, Some(&token)).await
            {
                Ok(()) => reload_stage(state, evt_tx, ctx, server_id, channel_id).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::EndStage {
            server_id,
            channel_id,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage/end");
            match post_json::<_, ()>(
                &state.http,
                &state.base_url,
                &path,
                &serde_json::Value::Null,
                Some(&token),
            )
            .await
            {
                Ok(()) => reload_stage(state, evt_tx, ctx, server_id, channel_id).await,
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::StartDm { user_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = StartDmRequest { user_id };
            match post_json::<_, Conversation>(
                &state.http,
                &state.base_url,
                "/api/conversations/dm",
                &body,
                Some(&token),
            )
            .await
            {
                Ok(conversation) => {
                    // The conversation is now the one being caught up on.
                    state.current_conversation = Some(conversation.id);
                    state.last_dm_message_id = 0;
                    send(Event::DmOpened(conversation));
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::LoadConversations => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match get_json::<Vec<Conversation>>(
                &state.http,
                &state.base_url,
                "/api/conversations",
                Some(&token),
            )
            .await
            {
                Ok(list) => send(Event::Conversations(list)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::OpenConversation { conversation_id } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            state.current_conversation = Some(conversation_id);
            state.last_dm_message_id = 0;
            let path = format!("/api/conversations/{conversation_id}/messages?limit=50");
            match get_json::<ConversationMessagesResponse>(
                &state.http,
                &state.base_url,
                &path,
                Some(&token),
            )
            .await
            {
                Ok(page) => {
                    if let Some(last) = page.messages.last() {
                        state.last_dm_message_id = last.id;
                    }
                    send(Event::ConversationMessages {
                        conversation_id,
                        messages: page.messages,
                        prepend: false,
                    });
                }
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::SendDmMessage {
            conversation_id,
            content,
        } => {
            let Some(token) = state.token.clone() else {
                return;
            };
            let body = SendMessageRequest {
                content,
                reply_to: None,
                attachment_ids: Vec::new(),
            };
            let path = format!("/api/conversations/{conversation_id}/messages");
            // The message comes back over the WebSocket; we only surface errors.
            match post_json::<_, ConversationMessage>(
                &state.http,
                &state.base_url,
                &path,
                &body,
                Some(&token),
            )
            .await
            {
                Ok(_) => {}
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::ListActivities => {
            let Some(token) = state.token.clone() else {
                return;
            };
            match get_json::<Vec<Activity>>(
                &state.http,
                &state.base_url,
                "/api/activities",
                Some(&token),
            )
            .await
            {
                Ok(activities) => send(Event::Activities(activities)),
                Err(e) => send(Event::Error(e)),
            }
        }
        Command::ListChannelActivities { channel_id } => {
            refresh_running_activities(state, channel_id, evt_tx, ctx).await;
        }
        Command::JoinActivity {
            channel_id,
            activity_id,
        } => {
            // Ask the server to add us as a participant. The server checks
            // that we may view the channel before doing so (NFR-2) and
            // broadcasts the new participant list to everyone in the
            // Activity.
            let _ = frame_tx.send(ClientEvent::ActivityJoin {
                channel_id,
                activity_id,
            });
            // Refresh the channel's running-activities list so the UI shows
            // the Activity we just joined.
            refresh_running_activities(state, channel_id, evt_tx, ctx).await;
        }
        Command::LeaveActivity {
            channel_id,
            activity_id,
        } => {
            let _ = frame_tx.send(ClientEvent::ActivityLeave {
                channel_id,
                activity_id,
            });
            refresh_running_activities(state, channel_id, evt_tx, ctx).await;
        }
        Command::SendActivityMessage {
            channel_id,
            activity_id,
            payload,
        } => {
            // Relay an opaque payload to the other participants of the
            // Activity. The server forwards it unchanged.
            let _ = frame_tx.send(ClientEvent::ActivityMessage {
                channel_id,
                activity_id,
                payload,
            });
        }
    }
}

/// Fetch the Activities running in `channel_id` and push them to the UI. Used
/// after joining or leaving so the channel's activity list stays current.
async fn refresh_running_activities(
    state: &State,
    channel_id: Uuid,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ctx: &egui::Context,
) {
    let Some(token) = state.token.clone() else {
        return;
    };
    let Some(server_id) = state.current_server else {
        return;
    };
    let path = format!("/api/servers/{server_id}/channels/{channel_id}/activities");
    if let Ok(activities) =
        get_json::<Vec<RunningActivity>>(&state.http, &state.base_url, &path, Some(&token)).await
    {
        let _ = evt_tx.send(Event::RunningActivities {
            channel_id,
            activities,
        });
        ctx.request_repaint();
    }
}

/// Percent-encode a string for use in a URL path segment.
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn finish_auth(
    state: &mut State,
    auth: AuthResponse,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ws_control_tx: &watch::Sender<Option<(String, String)>>,
    ctx: &egui::Context,
) {
    state.token = Some(auth.token.clone());
    let _ = ws_control_tx.send(Some((state.base_url.clone(), auth.token.clone())));
    let _ = evt_tx.send(Event::Authenticated {
        user: auth.user,
        token: auth.token,
        server_url: state.base_url.clone(),
    });
    ctx.request_repaint();
}

/// Fetch the current channel's messages newer than the watermark.
async fn catch_up(
    state: &State,
    server_id: Uuid,
    channel_id: Uuid,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ctx: &egui::Context,
) {
    let Some(token) = state.token.clone() else {
        return;
    };
    let path = format!(
        "/api/servers/{server_id}/channels/{channel_id}/messages?since={}&limit=100",
        state.last_message_id
    );
    if let Ok(page) =
        get_json::<MessagesResponse>(&state.http, &state.base_url, &path, Some(&token)).await
    {
        if !page.messages.is_empty() {
            let _ = evt_tx.send(Event::Messages {
                channel_id,
                messages: page.messages,
                has_more: false,
                prepend: false,
            });
            ctx.request_repaint();
        }
    }
}

/// Fetch the conversation messages missed while the socket was down, like
/// [`catch_up`] does for channels (ticket #47).
async fn catch_up_conversation(
    state: &State,
    conversation_id: Uuid,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ctx: &egui::Context,
) {
    let Some(token) = state.token.clone() else {
        return;
    };
    let path = format!(
        "/api/conversations/{conversation_id}/messages?since={}&limit=100",
        state.last_dm_message_id
    );
    if let Ok(page) =
        get_json::<ConversationMessagesResponse>(&state.http, &state.base_url, &path, Some(&token))
            .await
    {
        if !page.messages.is_empty() {
            let _ = evt_tx.send(Event::ConversationMessages {
                conversation_id,
                messages: page.messages,
                prepend: false,
            });
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// WebSocket reader
// ---------------------------------------------------------------------------

/// How long connecting to the server may take.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// How often the live connection is pinged.
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// With nothing received for this long, not even the answer to a ping, the
/// live connection is taken for dead and opened again.
const DEAD_AFTER: std::time::Duration = std::time::Duration::from_secs(25);

enum WsOutcome {
    /// The socket closed but we should keep the token.
    Clean,
    /// The socket errored.
    Failed,
}

async fn ws_reader(
    mut control: watch::Receiver<Option<(String, String)>>,
    evt_tx: mpsc::UnboundedSender<WsEvent>,
    mut frame_rx: mpsc::UnboundedReceiver<ClientEvent>,
) {
    let mut backoff = std::time::Duration::from_millis(500);
    loop {
        // Wait for a (base_url, token) to connect with. `borrow_and_update`
        // marks the value as seen, so only a later change interrupts a link.
        let (base_url, token) = loop {
            let current = control.borrow_and_update().clone();
            if let Some(pair) = current {
                break pair;
            }
            if control.changed().await.is_err() {
                return; // sender dropped
            }
        };

        // The link stays up until it ends or the control value changes (a
        // switch to another server, or sign-out). A change drops the old
        // connection at once and reconnects with the new value.
        let result = tokio::select! {
            result = stream_ws(&base_url, &token, &evt_tx, &mut frame_rx) => Some(result),
            _ = control.changed() => None,
        };
        match result {
            Some(WsOutcome::Clean) => {
                backoff = std::time::Duration::from_millis(500);
            }
            Some(WsOutcome::Failed) => {
                let _ = evt_tx.send(WsEvent::Disconnected);
            }
            None => {
                backoff = std::time::Duration::from_millis(500);
                continue;
            }
        }

        // A new sign-in does not have to wait. After a sign-out the loop goes
        // back to waiting for the next server.
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            changed = control.changed() => {
                if changed.is_err() {
                    return; // sender dropped
                }
            }
        }
        backoff = (backoff * 2).min(std::time::Duration::from_secs(8));
    }
}

async fn stream_ws(
    base_url: &str,
    token: &str,
    evt_tx: &mpsc::UnboundedSender<WsEvent>,
    frame_rx: &mut mpsc::UnboundedReceiver<ClientEvent>,
) -> WsOutcome {
    let ws_url = match rewrite_scheme(base_url) {
        Some(base) => format!("{}/api/ws?token={}", base.trim_end_matches('/'), token),
        None => return WsOutcome::Failed,
    };

    let connect = tokio_tungstenite::connect_async(ws_url);
    let (ws_stream, response) = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(Ok(pair)) => pair,
        _ => return WsOutcome::Failed,
    };
    // A successful WebSocket upgrade answers 101 Switching Protocols. That is
    // not a 2xx, so `is_success()` would wrongly reject it; check for 101.
    if response.status().as_u16() != 101 {
        return WsOutcome::Failed;
    }

    let (mut sink, mut stream) = ws_stream.split();
    // Signal that we are connected; the background task will catch up.
    let _ = evt_tx.send(WsEvent::Ready);

    // A connection can die without either side being told. The server answers
    // every ping, so silence means it is gone.
    let mut ping = tokio::time::interval(PING_INTERVAL);
    let mut last_received = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = ping.tick() => {
                if last_received.elapsed() > DEAD_AFTER {
                    return WsOutcome::Failed;
                }
                let frame = tungstenite::Message::Ping(Default::default());
                if sink.send(frame).await.is_err() {
                    return WsOutcome::Failed;
                }
            }
            // Frames the UI wants to send (Activity join/leave/message). The
            // socket is otherwise push-only; these drive the Activity relay
            // (ticket #17).
            frame = frame_rx.recv() => {
                if let Some(event) = frame {
                    let json = match serde_json::to_string(&event) {
                        Ok(json) => json,
                        Err(_) => continue,
                    };
                    if sink.send(tungstenite::Message::Text(json.into())).await.is_err() {
                        return WsOutcome::Failed;
                    }
                }
                // If the background task is gone, the channel closes and
                // `frame` is `None`; there is nothing more to send.
            }
            msg = stream.next() => {
                last_received = tokio::time::Instant::now();
                match msg {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<ServerEvent>(text.as_str()) {
                            let _ = evt_tx.send(WsEvent::Event(Box::new(event)));
                        }
                    }
                    Some(Ok(tungstenite::Message::Close(_))) => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return WsOutcome::Failed,
                }
            }
        }
    }
    WsOutcome::Clean
}

/// Turn an `http(s)://` base into the matching `ws(s)://` URL.
fn rewrite_scheme(url: &str) -> Option<String> {
    if let Some(rest) = url.strip_prefix("https://") {
        Some(format!("wss://{rest}"))
    } else {
        url.strip_prefix("http://")
            .map(|rest| format!("ws://{rest}"))
    }
}

// ---------------------------------------------------------------------------
// tiny REST helpers
// ---------------------------------------------------------------------------

/// Re-fetch the live state of a stage channel after a change and push it to
/// the UI, so the panel updates even if the WebSocket broadcast is delayed.
async fn reload_stage(
    state: &State,
    evt_tx: &mpsc::UnboundedSender<Event>,
    ctx: &egui::Context,
    server_id: Uuid,
    channel_id: Uuid,
) {
    let Some(token) = state.token.clone() else {
        return;
    };
    let path = format!("/api/servers/{server_id}/channels/{channel_id}/stage");
    if let Ok(stage) =
        get_json::<StageState>(&state.http, &state.base_url, &path, Some(&token)).await
    {
        let _ = evt_tx.send(Event::Stage(stage));
        ctx.request_repaint();
    }
}

async fn get_json<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    token: Option<&str>,
) -> Result<T, String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut req = http.get(&url);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    resp.json().await.map_err(|e| e.to_string())
}

async fn post_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    body: &Req,
    token: Option<&str>,
) -> Result<Resp, String> {
    request_json(reqwest::Method::POST, http, base, path, body, token).await
}

/// `PATCH` with a JSON body.
async fn patch_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    body: &Req,
    token: Option<&str>,
) -> Result<Resp, String> {
    request_json(reqwest::Method::PATCH, http, base, path, body, token).await
}

/// `PUT` with a JSON body.
async fn put_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    body: &Req,
    token: Option<&str>,
) -> Result<Resp, String> {
    request_json(reqwest::Method::PUT, http, base, path, body, token).await
}

/// `DELETE`. The response body is ignored; only the status matters.
async fn delete_json(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut req = http.delete(&url);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    Ok(())
}

/// One place that builds, sends and decodes a JSON request, so every verb
/// treats a non-2xx answer the same way.
async fn request_json<Req: serde::Serialize, Resp: serde::de::DeserializeOwned>(
    method: reqwest::Method,
    http: &reqwest::Client,
    base: &str,
    path: &str,
    body: &Req,
    token: Option<&str>,
) -> Result<Resp, String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut req = http.request(method, &url).json(body);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = req.send().await.map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    // Some endpoints answer 204 with no body.
    if resp.status() == reqwest::StatusCode::NO_CONTENT {
        return serde_json::from_str("null").map_err(|e| e.to_string());
    }
    resp.json().await.map_err(|e| e.to_string())
}

fn net_err(e: reqwest::Error) -> String {
    format!("could not reach the server: {e}")
}

async fn api_error(resp: reqwest::Response) -> String {
    resp.json::<ErrorBody>()
        .await
        .map(|b| b.error)
        .unwrap_or_else(|_| "request failed".into())
}

/// Guess a MIME type from a file's extension, so image attachments can be
/// previewed. Anything unknown is treated as a generic binary.
fn guess_content_type(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("txt") => "text/plain",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

/// Upload one file to a channel as multipart/form-data. Returns the stored
/// attachment's metadata, or the server's error message.
async fn upload_attachment_file(
    state: &State,
    server_id: Uuid,
    channel_id: Uuid,
    path: &std::path::Path,
    token: &str,
) -> Result<Attachment, String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| format!("could not read file: {e}"))?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(filename)
        .mime_str(guess_content_type(path))
        .map_err(|e| e.to_string())?;
    let form = reqwest::multipart::Form::new().part("file", part);
    let url = format!(
        "{}/api/servers/{server_id}/channels/{channel_id}/attachments",
        state.base_url.trim_end_matches('/')
    );
    let resp = state
        .http
        .post(&url)
        .bearer_auth(token)
        .multipart(form)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    resp.json::<Attachment>().await.map_err(|e| e.to_string())
}

/// Download an attachment's bytes and decode them to RGBA for an inline image
/// preview. `Err` means the download failed (worth retrying later); `Ok(None)`
/// means the bytes are not an image we can decode (never worth retrying).
async fn fetch_attachment_image(
    state: &State,
    id: Uuid,
    token: &str,
) -> Result<Option<(Vec<u8>, u32, u32)>, String> {
    fetch_decoded_image(state, &format!("/api/attachments/{id}"), token).await
}

/// Download the image at `path` on the server (an API path such as
/// `/api/attachments/{id}` or a profile picture) and decode it to RGBA. The
/// same loader serves attachment previews and profile pictures (ticket #69).
async fn fetch_decoded_image(
    state: &State,
    path: &str,
    token: &str,
) -> Result<Option<(Vec<u8>, u32, u32)>, String> {
    let url = format!("{}{path}", state.base_url.trim_end_matches('/'));
    let resp = state
        .http
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    // Decoding is CPU-bound, so keep it off the async worker threads.
    let decoded = tokio::task::spawn_blocking(move || {
        image::load_from_memory(&bytes)
            .ok()
            .map(|img| img.to_rgba8())
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(rgba) = decoded else {
        return Ok(None);
    };
    let (width, height) = rgba.dimensions();
    Ok(Some((rgba.into_raw(), width, height)))
}

/// Send a profile picture or server icon (ticket #69) as multipart/form-data to
/// `api_path`, with `method` (PUT sets it). The server checks the format and
/// the size; its refusal message is returned as the error.
async fn send_picture_file(
    state: &State,
    method: reqwest::Method,
    api_path: &str,
    file: &std::path::Path,
    token: &str,
) -> Result<(), String> {
    let bytes = tokio::fs::read(file)
        .await
        .map_err(|e| format!("could not read file: {e}"))?;
    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "picture".to_string());
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(filename)
        .mime_str(guess_content_type(file))
        .map_err(|e| e.to_string())?;
    let form = reqwest::multipart::Form::new().part("file", part);
    let url = format!("{}{api_path}", state.base_url.trim_end_matches('/'));
    let resp = state
        .http
        .request(method, &url)
        .bearer_auth(token)
        .multipart(form)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    Ok(())
}

/// Remove a profile picture or server icon (ticket #69).
async fn delete_picture(state: &State, api_path: &str, token: &str) -> Result<(), String> {
    let url = format!("{}{api_path}", state.base_url.trim_end_matches('/'));
    let resp = state
        .http
        .delete(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    Ok(())
}

/// Download an attachment's bytes and write them to `path`. Returns the server
/// error message on failure.
async fn download_attachment_file(
    state: &State,
    id: Uuid,
    path: &std::path::Path,
    token: &str,
) -> Result<(), String> {
    let url = format!(
        "{}/api/attachments/{id}",
        state.base_url.trim_end_matches('/')
    );
    let resp = state
        .http
        .get(&url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(net_err)?;
    if !resp.status().is_success() {
        return Err(api_error(resp).await);
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|e| format!("could not save file: {e}"))
}

/// Validate a stored token by fetching the user. Returns `None` if invalid.
async fn validate_token(state: &State, token: &str) -> Option<User> {
    get_json::<User>(&state.http, &state.base_url, "/api/me", Some(token))
        .await
        .ok()
}
