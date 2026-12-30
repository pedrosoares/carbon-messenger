//! The Carbonis desktop UI: an egui app built on the `carbonis-ui` widget
//! crate. Layout is Discord-like: server rail, channel list, message view and
//! member list, with a light blue glass theme and our own branding.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use carbonis_protocol::{
    invite_code_from_input, Activity, Attachment, AuditLogEntry, Channel, ChannelFollow,
    ChannelKind, ChannelOverride, CompleteOnboardingRequest, Conversation, ConversationMessage,
    CreateEventRequest, CreateOnboardingOptionRequest, CreateOnboardingQuestionRequest, ForumPost,
    ForumTag, Invite, InvokeCommandRequest, Member, Message, ModerationAction, OnboardingAnswer,
    OnboardingQuestion, OnboardingStatus, OverrideState, Permissions, PostSort, ReplyReference,
    Role, RunningActivity, ScheduledEvent, SearchHit, SearchPlace, Server, ServerDetail,
    ServerEvent, SlashCommand, StageState, Thread, UpdateEventRequest, UpdateWelcomeRequest, User,
    VerificationLevel, WelcomeScreen, WelcomeSuggestion, CHANNEL_PERMISSION_BITS,
    INVITE_LINK_PREFIX, MAX_WELCOME_CHANNELS, MAX_WELCOME_LINE, PERMISSION_BITS,
};
use carbonis_ui::theme::Colors;
use carbonis_ui::{
    icon, scroll_area, Button, Card, Checkbox, Dialog, IconButton, ListRow, ListSection, Material,
    Select, Slider, TextField, Toast, Toasts,
};
use egui::{Align, Align2, Color32, FontId, Layout, RichText, Sense, Ui, Vec2};
use uuid::Uuid;

use crate::activity_window::{ActivityWindow, ActivityWindowEvent, WindowCommand};
use crate::config::Session;
use crate::glass;
use crate::net::{self, Command, Event, NetHandle};
use crate::ptt::{self, PttHotkeys};
use crate::screen;
use crate::slash;
use crate::stream;
use crate::voice::{
    PttControl, VoiceManager, VoiceState, VoiceStatus, VoiceVideo, VOLUME_MAX, VOLUME_MIN,
};

/// Carbonis brand accent (blue), applied over the light glass scheme.
pub(crate) const BRAND: Color32 = Color32::from_rgb(0x3B, 0x7D, 0xD8);
pub(crate) const BRAND_ON: Color32 = Color32::WHITE;
/// The light blue glass palette of the main screen.
pub(crate) const GLASS_COLORS: Colors = Colors {
    primary: BRAND,
    on_primary: BRAND_ON,
    secondary: Color32::from_rgb(0xCF, 0xE2, 0xF7),
    on_secondary: Color32::from_rgb(0x0E, 0x2A, 0x4D),
    background: Color32::from_rgb(0xDC, 0xEA, 0xF8),
    surface: Color32::from_rgb(0xEE, 0xF5, 0xFD),
    on_surface: Color32::from_rgb(0x14, 0x23, 0x3D),
    on_surface_muted: Color32::from_rgb(0x4A, 0x60, 0x80),
    control: Color32::from_rgb(0xD3, 0xE3, 0xF5),
    outline: Color32::from_rgb(0x7F, 0x9C, 0xBF),
    separator: Color32::from_rgb(0xBF, 0xD3, 0xEA),
    error: Color32::from_rgb(0xB3, 0x26, 0x1E),
    on_error: Color32::WHITE,
};
/// A subtle tint drawn over the message a search jump landed on, so the user
/// can find it among the others.
const HIGHLIGHT: Color32 = Color32::from_rgba_unmultiplied_const(0x3B, 0x7D, 0xD8, 36);

/// The timeout the dialog offers first: ten minutes.
const DEFAULT_TIMEOUT_SECS: i64 = 10 * 60;

/// The longest timeout the dialog accepts, in minutes: 28 days, the server's
/// `MAX_TIMEOUT_SECS`.
const MAX_TIMEOUT_MINUTES: i64 = 28 * 24 * 60;

/// The durations the timeout dialog offers, as (label, seconds).
const TIMEOUT_PRESETS: &[(&str, i64)] = &[
    ("10 minutes", 10 * 60),
    ("1 hour", 60 * 60),
    ("8 hours", 8 * 60 * 60),
    ("1 day", 24 * 60 * 60),
    ("7 days", 7 * 24 * 60 * 60),
];

/// The emoji offered by the reaction picker.
/// The most the slash command list grows before scrolling.
const SLASH_LIST_HEIGHT: f32 = 132.0;

const EMOJI_PICKER: &[&str] = &[
    "\u{1f44d}",
    "\u{1f44e}",
    "\u{1f602}",
    "\u{2764}\u{fe0f}",
    "\u{1f389}",
    "\u{1f525}",
    "\u{1f440}",
    "\u{1f64f}",
    "\u{1f62e}",
    "\u{1f622}",
    "\u{2705}",
    "\u{274c}",
    "\u{1f914}",
    "\u{1f44f}",
    "\u{1f680}",
    "\u{1f4af}",
];

#[derive(PartialEq, Clone, Copy)]
enum Screen {
    Auth,
    Main,
}

#[derive(PartialEq, Clone, Copy)]
enum AuthMode {
    SignIn,
    Register,
}

/// What the central panel shows.
#[derive(PartialEq, Clone, Copy)]
enum MainView {
    Chat,
    Roles,
    Events,
    Onboarding,
    Search,
    Settings,
    /// The per-channel permission overrides of one channel (ticket #43).
    ChannelOverrides,
    /// The Activities (embedded games and apps) that can be run in the
    /// current channel, and those already running in it (ticket #17).
    Activities,
}

/// The role being edited in the role-management screen.
///
/// `id` is `None` while creating a new role. `granted` holds one flag per bit
/// in [`PERMISSION_BITS`], in that order, so the checkboxes and the bitset
/// cannot drift apart.
struct RoleEditor {
    id: Option<Uuid>,
    name: String,
    position: String,
    granted: Vec<bool>,
}

impl RoleEditor {
    /// Start editing an existing role.
    fn from_role(role: &Role) -> Self {
        Self {
            id: Some(role.id),
            name: role.name.clone(),
            position: role.position.to_string(),
            granted: PERMISSION_BITS
                .iter()
                .map(|(bit, _)| role.permissions.contains(*bit))
                .collect(),
        }
    }

    /// Start creating a role. `position` is empty, which means "top of the
    /// list" and is left to the server.
    fn new_role() -> Self {
        Self {
            id: None,
            name: String::new(),
            position: String::new(),
            granted: vec![false; PERMISSION_BITS.len()],
        }
    }

    /// The bitset the checkboxes currently describe.
    fn permissions(&self) -> Permissions {
        let mut out = Permissions::default();
        for (i, (bit, _)) in PERMISSION_BITS.iter().enumerate() {
            if self.granted.get(i).copied().unwrap_or(false) {
                out |= *bit;
            }
        }
        out
    }
}

/// One role's row in the channel-settings screen: the state chosen for each
/// channel-level permission, in [`CHANNEL_PERMISSION_BITS`] order.
struct OverrideRow {
    role_id: Uuid,
    role_name: String,
    /// True when the caller may change this role's overrides: the role sits
    /// strictly below the caller's highest role, or the caller owns the
    /// server.
    manageable: bool,
    /// One entry per bit in [`CHANNEL_PERMISSION_BITS`], in that order.
    states: Vec<OverrideState>,
}

/// The per-channel permission overrides being edited in the channel-settings
/// screen (ticket #43).
///
/// One row per role in the server, each holding one [`OverrideState`] per bit
/// in [`CHANNEL_PERMISSION_BITS`], in that order, so the selects and the
/// request cannot drift apart.
struct ChannelOverridesEditor {
    channel_id: Uuid,
    rows: Vec<OverrideRow>,
}

impl ChannelOverridesEditor {
    /// The request body: one entry per non-inherit choice.
    fn request(&self) -> Vec<ChannelOverride> {
        let mut out = Vec::new();
        for row in &self.rows {
            for (i, (bit, _)) in CHANNEL_PERMISSION_BITS.iter().enumerate() {
                let state = row.states.get(i).copied().unwrap_or(OverrideState::Inherit);
                if state != OverrideState::Inherit {
                    out.push(ChannelOverride {
                        role_id: row.role_id,
                        permission: *bit,
                        state,
                    });
                }
            }
        }
        out
    }
}

/// The event being created or edited in the event dialog.
///
/// `id` is `None` while creating a new event. `date` and `time` hold the local
/// start time exactly as the user typed it (`YYYY-MM-DD` and `HH:MM`); they
/// are parsed into Unix milliseconds when the dialog is saved, so the field
/// never fights the user over formatting while they type.
struct EventEditor {
    id: Option<Uuid>,
    name: String,
    description: String,
    date: String,
    time: String,
    /// The channel the event points at, if any.
    channel_id: Option<Uuid>,
    /// The free-text place, when the event is not tied to a channel.
    place: String,
}

impl EventEditor {
    /// Start editing an existing event. The start time is rendered back into
    /// the local date and time fields.
    fn from_event(event: &ScheduledEvent) -> Self {
        let (date, time) = split_local_time(event.starts_at);
        Self {
            id: Some(event.id),
            name: event.name.clone(),
            description: event.description.clone(),
            date,
            time,
            channel_id: event.channel_id,
            place: event.place.clone().unwrap_or_default(),
        }
    }

    /// Start creating an event, with the start time left empty.
    fn new_event() -> Self {
        Self {
            id: None,
            name: String::new(),
            description: String::new(),
            date: String::new(),
            time: String::new(),
            channel_id: None,
            place: String::new(),
        }
    }
}

/// The "Stream a game" dialog (ticket #29): the window to share and the frame
/// rate, with the windows the streamer can pick from.
struct StreamDialog {
    /// The picked window's id.
    window: Option<u32>,
    /// The frame rate: one of [`stream::FRAME_RATES`].
    fps: u32,
    windows: Vec<stream::WindowInfo>,
    /// Why the windows could not be listed, shown in the dialog.
    list_error: Option<String>,
}

/// The announcement channel whose follows are being managed, with the target
/// picked in the dialog.
#[derive(Clone)]
struct FollowEditor {
    source_server_id: Uuid,
    source_channel_id: Uuid,
    /// The server the announcements are copied into.
    target_server_id: Uuid,
    /// The channel of that server they are copied into.
    target_channel_id: Uuid,
}

/// The welcome-screen form in server settings.
struct WelcomeEditor {
    enabled: bool,
    description: String,
    /// The suggested channels and the line typed for each.
    channels: Vec<(Uuid, String)>,
}

impl WelcomeEditor {
    fn from_screen(screen: &WelcomeScreen) -> Self {
        Self {
            enabled: screen.enabled,
            description: screen.description.clone(),
            channels: screen
                .channels
                .iter()
                .map(|c| (c.channel_id, c.line.clone()))
                .collect(),
        }
    }
}

/// Render Unix milliseconds as the local `YYYY-MM-DD` and `HH:MM` pair used by
/// the event editor. Empty strings when the timestamp cannot be rendered.
fn split_local_time(ms: i64) -> (String, String) {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => (
            dt.format("%Y-%m-%d").to_string(),
            dt.format("%H:%M").to_string(),
        ),
        _ => (String::new(), String::new()),
    }
}

/// One option being edited in the question dialog: a label and the role it
/// grants. A `None` role means the option is not finished yet.
struct OptionEditor {
    label: String,
    role_id: Option<Uuid>,
}

/// The onboarding question being created in the question dialog.
///
/// Each option pairs a label with the role it grants. Only roles without
/// management or moderation permissions may be picked; the server refuses the
/// rest, and the dialog only offers the grantable ones.
struct OnboardingQuestionEditor {
    prompt: String,
    options: Vec<OptionEditor>,
}

impl OnboardingQuestionEditor {
    /// Start creating a question with one empty option.
    fn new_question() -> Self {
        Self {
            prompt: String::new(),
            options: vec![OptionEditor {
                label: String::new(),
                role_id: None,
            }],
        }
    }
}

/// The answer to "which slash commands can I run here?".
type CommandList = Result<Vec<SlashCommand>, String>;

pub struct App {
    // networking
    net: NetHandle,
    evt_rx: tokio::sync::mpsc::UnboundedReceiver<Event>,
    /// The voice channel connection: join/leave, mute/deafen and the
    /// participant list.
    voice: VoiceManager,
    /// Screen sharing (ticket #28): the source picker while it is open, with
    /// the sources listed when it opened, or why none could be listed.
    screen_picker: Option<Result<Vec<screen::CaptureTarget>, String>>,
    /// Sharers whose screen the user chose to watch, by identity.
    watching: HashSet<String>,
    /// The texture of each watched screen, by sharer identity, with the frame
    /// it shows so a newer frame is uploaded.
    share_textures: HashMap<String, (Arc<screen::ShareFrame>, egui::TextureHandle)>,

    // session
    session: Session,
    screen: Screen,
    user: Option<User>,

    // auth form
    auth_mode: AuthMode,
    email: String,
    password: String,
    username: String,
    server_url: String,
    auth_error: Option<String>,
    busy: bool,

    // main state
    servers: Vec<Server>,
    current_server: Option<Server>,
    channels: Vec<Channel>,
    members: Vec<Member>,
    /// The server's roles, ordered by position (highest first).
    roles: Vec<Role>,
    current_channel: Option<Channel>,
    messages: Vec<Message>,
    has_more: bool,
    input: String,
    /// The slash commands of one channel, loaded when "/" is typed there:
    /// `None` inside while loading, an error when they cannot be run.
    slash_commands: Option<(Uuid, Option<CommandList>)>,
    /// The bot whose command was picked from the list, for when two bots
    /// share a command name.
    picked_bot: Option<Uuid>,
    /// Put the cursor back at the end of the composer on the next frame.
    refocus_input: bool,
    /// Names of the slash commands still waiting for their bot.
    running_commands: Vec<String>,
    /// The message the next sent message replies to, with its quote. Set by
    /// the reply affordance on a message and cleared once the reply is sent
    /// or cancelled.
    replying_to: Option<ReplyReference>,
    /// Screen rects of the messages currently rendered, so clicking a reply
    /// quote can scroll to its parent.
    message_rects: std::collections::HashMap<i64, egui::Rect>,
    /// The message whose emoji picker is currently open, if any.
    emoji_picker_for: Option<i64>,

    // direct messages and group chats (ticket #47)
    /// The conversation open in the main panel, if any. While it is set the
    /// conversation view replaces the channel view.
    open_conversation: Option<Conversation>,
    /// The messages of [`Self::open_conversation`], oldest first.
    dm_messages: Vec<ConversationMessage>,
    /// The text in the conversation composer.
    dm_input: String,
    /// The caller's conversations, for the direct-messages list (ticket #48).
    conversations: Vec<Conversation>,

    // file attachments (ticket #21)
    /// Files uploaded to the current channel that are waiting to be sent with
    /// the next message. Cleared once the message is sent or the channel
    /// changes.
    pending_attachments: Vec<Attachment>,
    /// Decoded image previews, keyed by attachment id, so an image attachment
    /// can be shown inline without re-downloading on every frame.
    attachment_images: std::collections::HashMap<Uuid, egui::ColorImage>,
    /// Attachments whose preview has been requested, so each is fetched once.
    attachment_requested: std::collections::HashSet<Uuid>,
    /// Uploaded textures for the decoded previews, created once per image.
    attachment_textures: std::collections::HashMap<Uuid, egui::TextureHandle>,

    // message search (ticket #6)
    /// The text in the search box.
    search_query: String,
    /// The most recent search results, newest first.
    search_results: Vec<SearchHit>,
    /// Whether a search has run, so the screen can tell "not searched yet"
    /// from "no results".
    search_ran: bool,
    /// Whether a search is in flight, to show a subtle busy hint.
    search_busy: bool,
    /// A search result the user clicked, waiting for its channel to load so
    /// the jump can be issued.
    pending_jump: Option<SearchHit>,
    /// The message to scroll to and highlight once its channel is rendered.
    scroll_to_message: Option<i64>,
    /// True right after a jump: scroll to `scroll_to_message` once, then stop
    /// so the user can scroll away freely.
    scroll_pending: bool,

    // forum channels
    /// The current forum channel's posts, in the order `post_sort` picks.
    posts: Vec<ForumPost>,
    /// How the post list is ordered: Latest activity by default (ticket #59).
    post_sort: PostSort,
    /// Show only the posts carrying this tag; `None` shows all posts (ticket #61).
    post_tag_filter: Option<Uuid>,
    /// The post being read; `None` shows the list.
    open_post: Option<ForumPost>,
    /// The "New post" form, when open: (title, text).
    post_draft: Option<(String, String)>,
    /// The tags of the current forum channel, by name (ticket #60).
    forum_tags: Vec<ForumTag>,
    /// The tags picked for the post being drafted (ticket #60).
    post_draft_tags: Vec<Uuid>,
    /// The forum tag manager dialog, and its "new tag" name (ticket #60).
    show_tag_manager: bool,
    new_tag_name: String,
    /// A post is being sent.
    posting: bool,
    /// A search jump into a forum: the post to open once the list arrives.
    pending_post_message: Option<Uuid>,
    /// The replies of the open post, oldest first (ticket #58). The post's
    /// own text is the first message of the discussion and is shown above.
    post_replies: Vec<Message>,
    /// The reply being composed in the open post.
    post_reply_draft: String,

    // threads (ticket #20)
    /// The current channel's threads, newest activity first.
    threads: Vec<Thread>,
    /// Whether the channel's thread list panel is open.
    show_threads: bool,
    /// The thread being read; while it is set the thread view replaces the
    /// channel view.
    open_thread: Option<Thread>,
    /// The messages of [`Self::open_thread`], oldest first.
    thread_messages: Vec<Message>,
    /// The text in the thread composer.
    thread_input: String,
    /// The message a new thread is being started from, with the title draft:
    /// (message id, title).
    new_thread: Option<(i64, String)>,

    // activities (ticket #17)
    /// The Activities registered on the server, offered in the channel's
    /// activity picker.
    activities: Vec<Activity>,
    /// The Activities currently running in the current channel, with their
    /// participants.
    running_activities: Vec<RunningActivity>,
    /// The Activity window currently open, if any. Dropping it closes the
    /// window; the UI also sends [`Command::LeaveActivity`] so the server
    /// drops the participant.
    activity_window: Option<ActivityWindow>,
    /// Events coming from the Activity window's webview (messages the web app
    /// sent, and the window closing).
    activity_out_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ActivityWindowEvent>>,

    // role management
    view: MainView,
    /// The role open in the editor; `id: None` means a new role.
    role_editor: Option<RoleEditor>,
    /// The channel whose per-channel overrides are open in the settings
    /// screen (ticket #43); `None` while they are loading.
    channel_overrides_editor: Option<ChannelOverridesEditor>,

    // server settings
    /// The verification level picked in the settings screen.
    settings_level: VerificationLevel,
    /// The verification duration picked in the settings screen, in seconds,
    /// held as the user typed it.
    settings_duration: String,

    // welcome screen
    /// The current server's welcome screen; its `show` flag opens the dialog.
    welcome: Option<WelcomeScreen>,
    /// The form in server settings, once the screen has been loaded.
    welcome_editor: Option<WelcomeEditor>,

    // scheduled events
    /// The current server's upcoming events, soonest first.
    events: Vec<ScheduledEvent>,
    /// The event open in the create/edit dialog; `id: None` means a new event.
    event_editor: Option<EventEditor>,
    /// The event awaiting confirmation before cancellation.
    confirm_delete_event: Option<Uuid>,

    // member onboarding
    /// The current server's onboarding: its questions and whether the caller
    /// has completed them.
    onboarding: Option<OnboardingStatus>,
    /// The answers picked so far, question id to option id.
    onboarding_answers: std::collections::HashMap<Uuid, Uuid>,
    /// The question open in the create dialog.
    onboarding_editor: Option<OnboardingQuestionEditor>,
    /// The question awaiting confirmation before deletion.
    confirm_delete_question: Option<Uuid>,
    /// Whether the welcome screen (the onboarding dialog for new members) is
    /// open.
    show_welcome: bool,

    // dialogs
    show_add: bool,
    show_create_server: bool,
    create_server_name: String,
    show_join: bool,
    join_input: String,
    show_create_channel: bool,
    create_channel_name: String,
    /// The kind picked in the create-channel dialog.
    create_channel_kind: ChannelKind,
    /// The live state of the stage channel currently open, if any (ticket #11).
    stage: Option<StageState>,
    /// The topic draft in the stage start field.
    stage_topic_draft: String,

    // announcement channels
    /// The announcement channel whose follows are being managed.
    follow_editor: Option<FollowEditor>,
    /// The channels the announcement channel in [`Self::follow_editor`] is
    /// followed into.
    follows: Vec<ChannelFollow>,
    /// Cache of the channels of the servers the follow dialog can copy into,
    /// as (server_id, channels). Loaded on demand with
    /// [`Command::LoadServerChannels`](crate::net::Command::LoadServerChannels)
    /// when the dialog picks a target server.
    follow_target_channels: Vec<(Uuid, Vec<Channel>)>,
    show_invite: bool,
    invite: Option<Invite>,
    /// The role awaiting confirmation before deletion.
    confirm_delete_role: Option<Uuid>,

    // moderation: timeouts
    /// The member whose timeout is being chosen in the dialog.
    timeout_target: Option<Uuid>,
    /// The duration picked in the timeout dialog, in seconds.
    timeout_duration_secs: i64,
    /// The text typed in the dialog's Minutes field, kept as typed.
    timeout_minutes_text: String,
    /// The member whose timeout is about to be ended early.
    end_timeout_target: Option<Uuid>,
    /// The reason typed in either timeout dialog, for the audit log.
    moderation_reason: String,

    // moderation: audit log
    /// The loaded entries of the current server's audit log, newest first.
    audit_entries: Vec<AuditLogEntry>,
    /// Whether the server has entries older than those loaded.
    audit_has_more: bool,

    // status
    ws_connected: bool,
    toasts: Toasts<()>,

    // push-to-talk (ticket #26)
    /// The push-to-talk state shared with the voice task and the global-hotkey
    /// listener.
    ptt: PttControl,
    /// The system-wide hotkey registration, when the platform allows it.
    ptt_hotkeys: Option<PttHotkeys>,
    /// Why the global hotkey could not be registered, shown in the voice
    /// settings dialog.
    ptt_error: Option<String>,
    /// One texture per participant with a live camera, with the frame number
    /// it shows (ticket #9). Entries go when the participant's video does.
    voice_textures: HashMap<String, (u64, egui::TextureHandle)>,
    /// The voice settings dialog is open.
    voice_settings_open: bool,
    /// The "Stream a game" dialog, while it is open (ticket #29).
    stream_dialog: Option<StreamDialog>,
    /// The picture of the stream being watched, with the frame number it shows.
    watch_texture: Option<(u64, egui::TextureHandle)>,
    /// The dialog is waiting for the next key press to bind.
    ptt_capturing: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, handle: tokio::runtime::Handle) -> Self {
        // Light blue glass theme with our own brand colour.
        carbonis_ui::set_theme(
            &cc.egui_ctx,
            Arc::new(Material::new(false).with_colors(GLASS_COLORS)),
        );

        let session = Session::load();
        let server_url = session.server_url.clone();

        // Push-to-talk (ticket #26): restore the stored mode and key, then
        // register the key system-wide so it works while the app is not
        // focused. On Wayland the registration fails; the UI says so.
        let ptt = PttControl::new();
        ptt.set_enabled(session.voice_ptt_enabled);
        let mut ptt_hotkeys = None;
        let mut ptt_error = None;
        match PttHotkeys::new() {
            Ok(mut hotkeys) => {
                ptt::spawn_event_loop(ptt.clone(), hotkeys.current_id());
                if !session.voice_ptt_key.is_empty() {
                    match session
                        .voice_ptt_key
                        .parse::<global_hotkey::hotkey::HotKey>()
                    {
                        Ok(hotkey) => {
                            if let Err(e) = hotkeys.set_key(hotkey) {
                                ptt_error = Some(e);
                            }
                        }
                        Err(_) => {
                            ptt_error =
                                Some("The stored push-to-talk key is not valid.".to_string());
                        }
                    }
                }
                ptt_hotkeys = Some(hotkeys);
            }
            Err(e) => ptt_error = Some(e),
        }

        let voice = VoiceManager::spawn(&handle, cc.egui_ctx.clone(), ptt.clone());
        // Show the persisted noise suppression choice before the first join.
        voice.init_noise_suppression(session.noise_suppression);
        let (net, evt_rx) = net::spawn(cc.egui_ctx.clone(), session.clone(), handle);

        // If we have a stored token, start on the main screen and validate it
        // in the background; otherwise show the sign-in screen.
        let screen = if session.token.is_some() {
            Screen::Main
        } else {
            Screen::Auth
        };

        Self {
            net,
            evt_rx,
            voice,
            screen_picker: None,
            watching: HashSet::new(),
            share_textures: HashMap::new(),
            session,
            screen,
            user: None,
            auth_mode: AuthMode::SignIn,
            email: String::new(),
            password: String::new(),
            username: String::new(),
            server_url,
            auth_error: None,
            busy: false,
            servers: Vec::new(),
            current_server: None,
            channels: Vec::new(),
            members: Vec::new(),
            roles: Vec::new(),
            current_channel: None,
            messages: Vec::new(),
            has_more: false,
            input: String::new(),
            slash_commands: None,
            picked_bot: None,
            refocus_input: false,
            running_commands: Vec::new(),
            replying_to: None,
            message_rects: std::collections::HashMap::new(),
            emoji_picker_for: None,
            open_conversation: None,
            conversations: Vec::new(),
            dm_messages: Vec::new(),
            dm_input: String::new(),
            pending_attachments: Vec::new(),
            attachment_images: std::collections::HashMap::new(),
            attachment_requested: std::collections::HashSet::new(),
            attachment_textures: std::collections::HashMap::new(),
            search_query: String::new(),
            search_results: Vec::new(),
            search_ran: false,
            search_busy: false,
            pending_jump: None,
            scroll_to_message: None,
            scroll_pending: false,
            posts: Vec::new(),
            post_sort: PostSort::default(),
            post_tag_filter: None,
            open_post: None,
            post_draft: None,
            forum_tags: Vec::new(),
            post_draft_tags: Vec::new(),
            show_tag_manager: false,
            new_tag_name: String::new(),
            posting: false,
            pending_post_message: None,
            post_replies: Vec::new(),
            post_reply_draft: String::new(),

            // threads (ticket #20)
            threads: Vec::new(),
            show_threads: false,
            open_thread: None,
            thread_messages: Vec::new(),
            thread_input: String::new(),
            new_thread: None,
            activities: Vec::new(),
            running_activities: Vec::new(),
            activity_window: None,
            activity_out_rx: None,
            view: MainView::Chat,
            role_editor: None,
            channel_overrides_editor: None,
            settings_level: VerificationLevel::None,
            settings_duration: String::new(),
            welcome: None,
            welcome_editor: None,
            events: Vec::new(),
            event_editor: None,
            confirm_delete_event: None,
            onboarding: None,
            onboarding_answers: std::collections::HashMap::new(),
            onboarding_editor: None,
            confirm_delete_question: None,
            show_welcome: false,
            show_add: false,
            show_create_server: false,
            create_server_name: String::new(),
            show_join: false,
            join_input: String::new(),
            show_create_channel: false,
            create_channel_name: String::new(),
            create_channel_kind: ChannelKind::Text,
            stage: None,
            stage_topic_draft: String::new(),
            follow_editor: None,
            follows: Vec::new(),
            follow_target_channels: Vec::new(),
            show_invite: false,
            invite: None,
            confirm_delete_role: None,
            timeout_target: None,
            timeout_duration_secs: DEFAULT_TIMEOUT_SECS,
            timeout_minutes_text: (DEFAULT_TIMEOUT_SECS / 60).to_string(),
            end_timeout_target: None,
            moderation_reason: String::new(),
            audit_entries: Vec::new(),
            audit_has_more: false,
            ws_connected: false,
            toasts: Toasts::default(),
            ptt,
            ptt_hotkeys,
            ptt_error,
            voice_settings_open: false,
            stream_dialog: None,
            watch_texture: None,
            ptt_capturing: false,
            voice_textures: HashMap::new(),
        }
    }

    // -- events -----------------------------------------------------------

    fn drain_events(&mut self) {
        while let Ok(evt) = self.evt_rx.try_recv() {
            self.handle_event(evt);
        }
    }

    fn handle_event(&mut self, evt: Event) {
        match evt {
            Event::Authenticated {
                user,
                token,
                server_url,
            } => {
                self.user = Some(user.clone());
                self.screen = Screen::Main;
                self.auth_error = None;
                self.busy = false;
                self.session.token = Some(token);
                self.session.user = Some(user);
                self.session.server_url = server_url;
                self.session.save();
                self.net.send(Command::RefreshServers);
                self.net.send(Command::LoadConversations);
            }
            Event::AuthFailed(msg) => {
                // Stored session no longer valid: back to sign-in.
                self.screen = Screen::Auth;
                self.user = None;
                self.session.clear_token();
                self.session.save();
                self.busy = false;
                self.auth_error = Some(msg);
            }
            Event::Error(msg) => {
                self.busy = false;
                if self.screen == Screen::Auth {
                    // The auth screen has no toast layer; show it inline.
                    self.auth_error = Some(msg);
                } else {
                    self.toasts.add(Toast::new(msg));
                }
            }
            Event::Servers(list) => {
                self.servers = list;
                // After a restart nothing is selected; open the first server
                // so the channel list is not empty until the user clicks.
                if self.current_server.is_none() {
                    if let Some(server) = self.servers.first().cloned() {
                        self.net.send(Command::OpenServer {
                            server_id: server.id,
                        });
                    }
                }
            }
            Event::ServerDetail(detail) => {
                self.apply_server_detail(detail);
            }
            // The channel list was re-fetched after overrides or roles
            // changed (ticket #44): swap it in without disturbing the open
            // channel unless that channel is no longer visible.
            Event::ServerDetailRefreshed(detail) => {
                self.apply_server_detail_refreshed(detail);
            }
            Event::Roles(roles) => {
                self.roles = sort_roles(roles);
                // Drop the editor if the role it was editing went away.
                if let Some(editor) = &self.role_editor {
                    if let Some(id) = editor.id {
                        if !self.roles.iter().any(|r| r.id == id) {
                            self.role_editor = None;
                        }
                    }
                }
            }
            Event::AuditLog {
                server_id,
                before,
                page,
            } => {
                if self.current_server.as_ref().map(|s| s.id) != Some(server_id) {
                    return; // stale
                }
                match before {
                    None => self.audit_entries = page.entries,
                    // Only extend the list the page was asked for.
                    Some(before) if self.audit_entries.last().map(|e| e.id) == Some(before) => {
                        self.audit_entries.extend(page.entries);
                    }
                    Some(_) => return,
                }
                self.audit_has_more = page.has_more;
            }
            // The stored overrides of the channel whose settings are open
            // (ticket #43): build or refresh the editor.
            Event::ChannelOverrides {
                channel_id,
                overrides,
            } => {
                if self.channel_overrides_editor.as_ref().map(|e| e.channel_id) == Some(channel_id)
                    || self.view == MainView::ChannelOverrides
                {
                    self.apply_channel_overrides(&overrides);
                }
            }
            Event::Welcome(screen) => {
                if self.current_server.as_ref().map(|s| s.id) != Some(screen.server_id) {
                    return; // stale
                }
                // Fill the settings form once; never overwrite what is typed.
                if self.view == MainView::Settings && self.welcome_editor.is_none() {
                    self.welcome_editor = Some(WelcomeEditor::from_screen(&screen));
                }
                self.welcome = Some(screen);
            }
            Event::WelcomeSaved(screen) => {
                self.toasts.add(Toast::new("Welcome screen saved."));
                if self.current_server.as_ref().map(|s| s.id) == Some(screen.server_id) {
                    self.welcome_editor = Some(WelcomeEditor::from_screen(&screen));
                    self.welcome = Some(screen);
                }
            }
            Event::Events(events) => {
                self.events = events;
                // Drop the editor if the event it was editing went away.
                if let Some(editor) = &self.event_editor {
                    if let Some(id) = editor.id {
                        if !self.events.iter().any(|e| e.id == id) {
                            self.event_editor = None;
                        }
                    }
                }
            }
            Event::Onboarding { server_id, status } => {
                let in_current = self.current_server.as_ref().map(|s| s.id) == Some(server_id);
                if !in_current {
                    return; // stale: the user switched servers
                }
                self.onboarding = Some(status.clone());
                // A new member who has not been through onboarding yet sees
                // the welcome screen right away. The owner sets the questions
                // up and is not a new member, so they are not prompted.
                let is_owner = self
                    .current_server
                    .as_ref()
                    .map(|s| self.user.as_ref().map(|u| u.id) == Some(s.owner_id))
                    .unwrap_or(false);
                if !status.completed && !status.questions.is_empty() && !is_owner {
                    self.show_welcome = true;
                }
            }
            Event::Posts { channel_id, posts } => {
                if self.current_channel.as_ref().map(|c| c.id) != Some(channel_id) {
                    return; // stale
                }
                self.posts = posts;
                sort_posts(&mut self.posts, self.post_sort);
                if let Some(target) = self.pending_post_message.take() {
                    if let Some(post) = self.posts.iter().find(|p| p.id == target).cloned() {
                        self.show_post(post);
                    }
                }
            }
            Event::PostCreated(post) => {
                self.posting = false;
                if self.current_channel.as_ref().map(|c| c.id) == Some(post.channel_id) {
                    self.post_draft = None;
                    self.add_post(post);
                }
            }
            Event::PostFailed(msg) => {
                self.posting = false;
                self.toasts.add(Toast::new(msg));
            }
            Event::Tags { channel_id, tags } => {
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    self.forum_tags = tags;
                }
            }
            Event::TagCreated(tag) => {
                if self.current_channel.as_ref().map(|c| c.id) == Some(tag.channel_id) {
                    self.new_tag_name.clear();
                    self.forum_tags.push(tag);
                    self.forum_tags.sort_by(|a, b| a.name.cmp(&b.name));
                }
            }
            // A deleted tag leaves the tag list, the draft and every post that
            // carried it (ticket #60).
            Event::TagDeleted { channel_id, tag_id } => {
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    self.forum_tags.retain(|t| t.id != tag_id);
                    self.post_draft_tags.retain(|id| *id != tag_id);
                    if self.post_tag_filter == Some(tag_id) {
                        self.post_tag_filter = None;
                    }
                    for post in self.posts.iter_mut().chain(self.open_post.iter_mut()) {
                        post.tags.retain(|t| t.id != tag_id);
                    }
                }
            }
            // The replies of the post being read, oldest first (ticket #58).
            Event::PostReplies { post_id, messages } => {
                if self.open_post.as_ref().map(|p| p.id) == Some(post_id) {
                    self.post_replies = messages;
                }
            }
            Event::Threads {
                channel_id,
                threads,
            } => {
                if self.current_channel.as_ref().map(|c| c.id) != Some(channel_id) {
                    return; // stale
                }
                self.threads = threads;
            }
            Event::ThreadMessages {
                thread_id,
                messages,
            } => {
                if self.open_thread.as_ref().map(|t| t.id) != Some(thread_id) {
                    return; // stale
                }
                self.thread_messages = messages;
            }
            Event::Follows(follows) => {
                self.follows = follows;
            }
            Event::ServerChannels {
                server_id,
                channels,
            } => {
                // Cache the server's channels for the follow dialog's picker.
                match self
                    .follow_target_channels
                    .iter_mut()
                    .find(|(id, _)| *id == server_id)
                {
                    Some((_, cached)) => *cached = channels,
                    None => self.follow_target_channels.push((server_id, channels)),
                }
            }
            Event::VoiceTokenReady {
                channel_id,
                url,
                token,
                can_publish,
                can_publish_video,
                can_stream,
                media,
            } => {
                // Screen sharing is allowed only if the server said so
                // (ticket #28); the media server enforces it too.
                self.voice.set_can_stream(can_stream);
                // The server checked join permission before issuing the token;
                // connect to the media server with it. A listen-only token
                // (stage audience) connects without publishing the mic, and
                // a token without the Video permission cannot publish camera.
                let name = self
                    .user
                    .as_ref()
                    .map(|u| u.username.clone())
                    .unwrap_or_default();
                self.voice.join(
                    url,
                    token,
                    name,
                    channel_id,
                    self.session.noise_suppression,
                    can_publish,
                    can_publish_video,
                    can_stream,
                    media,
                );
            }
            // The live state of a stage channel changed (ticket #11). Update
            // the panel, and if the local user's speaker status changed while
            // connected to this stage, rejoin so the media server enforces the
            // new publish permission (an audience member must not publish).
            Event::Stage(stage) => self.apply_stage(stage),
            // A file upload finished: show it as a pending attachment in the
            // composer, and fetch a preview if it is an image. The upload may
            // have finished after the user switched channels; a file picked in
            // one channel must never ride into another channel's composer, so
            // only accept the result for the channel it was uploaded to.
            Event::AttachmentUploaded(channel_id, attachment) => {
                if self.current_channel.as_ref().map(|c| c.id) != Some(channel_id) {
                    return; // stale: the user left the channel while it uploaded
                }
                self.pending_attachments.push(attachment.clone());
                if self.is_image(&attachment) {
                    self.request_preview(attachment.id);
                }
            }
            // An attachment's image was decoded: cache it for the preview.
            Event::AttachmentImage {
                id,
                rgba,
                width,
                height,
            } => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [width as usize, height as usize],
                    &rgba,
                );
                self.attachment_images.insert(id, image);
            }
            // A preview download failed: forget the request so that the next
            // message list load can try it again.
            Event::AttachmentImageFailed(id) => {
                self.attachment_requested.remove(&id);
            }
            // An attachment was saved to disk: confirm it.
            Event::AttachmentDownloaded(filename) => {
                self.toasts.add(Toast::new(format!("Saved {filename}")));
            }
            Event::Messages {
                channel_id,
                messages,
                has_more,
                prepend,
            } => {
                if self.current_channel.as_ref().map(|c| c.id) != Some(channel_id) {
                    return; // stale
                }
                self.has_more = has_more;
                if prepend {
                    // Older history: put it before what we have, no duplicates.
                    let existing_first = self.messages.first().map(|m| m.id);
                    for m in messages.into_iter().rev() {
                        if existing_first.is_none_or(|first| m.id < first) {
                            self.messages.insert(0, m);
                        }
                    }
                } else {
                    self.append_messages(messages);
                }
                // Older pages bring images too: fetch their previews.
                self.request_missing_previews();
            }
            Event::SearchResults(results) => {
                self.search_results = results;
                self.search_ran = true;
                self.search_busy = false;
            }
            // A DM was started (or reused): open the conversation view and
            // load its history (ticket #47).
            Event::DmOpened(conversation) => {
                self.open_conversation = Some(conversation.clone());
                self.dm_messages = Vec::new();
                self.dm_input = String::new();
                self.net.send(Command::OpenConversation {
                    conversation_id: conversation.id,
                });
                // A new DM belongs in the list too (ticket #48).
                self.net.send(Command::LoadConversations);
            }
            Event::Conversations(list) => {
                self.conversations = list;
            }
            Event::ConversationMessages {
                conversation_id,
                messages,
                prepend,
                ..
            } => {
                if self
                    .open_conversation
                    .as_ref()
                    .map(|c| c.id)
                    .is_none_or(|id| id != conversation_id)
                {
                    return; // stale
                }
                if prepend {
                    // Older history: put it before what we have, no duplicates.
                    let existing_first = self.dm_messages.first().map(|m| m.id);
                    for m in messages.into_iter().rev() {
                        if existing_first.is_none_or(|first| m.id < first) {
                            self.dm_messages.insert(0, m);
                        }
                    }
                } else if self.dm_messages.is_empty() {
                    self.dm_messages = messages;
                } else {
                    self.append_dm_messages(messages);
                }
            }
            // A window of messages centred on a search result: replace the
            // current channel's list and scroll to the target once rendered.
            Event::MessagesAround {
                channel_id,
                messages,
                has_more,
                target,
            } => {
                if self.current_channel.as_ref().map(|c| c.id) != Some(channel_id) {
                    return; // stale
                }
                self.messages = messages;
                self.has_more = has_more;
                // The window replaced the list, so old rects are stale.
                self.message_rects.clear();
                self.scroll_to_message = Some(target);
                self.scroll_pending = true;
                self.request_missing_previews();
            }
            Event::Live(event) => self.handle_live(event),
            Event::Commands { channel_id, result } => {
                if let Some((id, commands)) = &mut self.slash_commands {
                    if *id == channel_id {
                        *commands = Some(result);
                    }
                }
            }
            Event::CommandFinished { name, error } => {
                if let Some(at) = self.running_commands.iter().position(|n| *n == name) {
                    self.running_commands.remove(at);
                }
                if let Some(error) = error {
                    self.toasts.add(Toast::new(format!("/{name}: {error}")));
                }
            }
            Event::WsReady => {
                self.ws_connected = true;
                // Catch up on posts created while disconnected.
                self.load_posts();
                // And on direct messages (ticket #48).
                self.net.send(Command::LoadConversations);
            }
            Event::WsDisconnected => self.ws_connected = false,
            Event::InviteCreated(invite) => {
                self.invite = Some(invite);
                self.show_invite = true;
            }
            Event::Activities(activities) => {
                self.activities = activities;
            }
            Event::RunningActivities {
                channel_id,
                activities,
            } => {
                // Only apply if this is still the open channel.
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    self.running_activities = activities;
                }
            }
            Event::LoggedOut => {
                self.reset_to_auth();
            }
        }
    }

    fn handle_live(&mut self, event: ServerEvent) {
        // A moderation action adds to the audit log: refresh it when shown.
        if let ServerEvent::MemberTimedOut { server_id, .. }
        | ServerEvent::MemberTimeoutRemoved { server_id, .. }
        | ServerEvent::MemberBanned { server_id, .. }
        | ServerEvent::MemberUnbanned { server_id, .. } = &event
        {
            if self.view == MainView::Settings
                && self.current_server.as_ref().map(|s| s.id) == Some(*server_id)
                && self.can_view_audit_log()
            {
                self.load_audit_log(None);
            }
        }
        match event {
            ServerEvent::MessageCreated {
                server_id,
                channel_id,
                message,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(channel_id)
                {
                    self.append_messages(vec![message]);
                }
            }
            ServerEvent::ForumPostCreated { server_id, post } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(post.channel_id)
                {
                    self.add_post(post);
                }
            }
            // A reply arrives live for everyone reading the post (ticket
            // #58); it belongs to that post alone.
            ServerEvent::PostReplyCreated {
                server_id,
                channel_id,
                post_id,
                message,
            } => {
                // The list moves the post with its newest reply (ticket #59),
                // for every member viewing the channel, not only the reader.
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(channel_id)
                {
                    self.bump_post_activity(post_id, message.created_at);
                }
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(channel_id)
                    && self.open_post.as_ref().map(|p| p.id) == Some(post_id)
                    && !self.post_replies.iter().any(|m| m.id == message.id)
                {
                    self.post_replies.push(message);
                }
            }
            // A new thread appears in the channel's thread list live
            // (ticket #20).
            ServerEvent::ThreadCreated {
                server_id,
                channel_id,
                thread,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(channel_id)
                    && !self.threads.iter().any(|t| t.id == thread.id)
                {
                    self.threads.push(thread);
                    self.threads.sort_by_key(|t| {
                        (
                            std::cmp::Reverse(t.last_message_at),
                            std::cmp::Reverse(t.id),
                        )
                    });
                }
            }
            // A thread message arrives live: show it in the open thread, and
            // keep the thread list's counters in step (ticket #20).
            ServerEvent::ThreadMessageCreated {
                server_id,
                channel_id,
                thread_id,
                message,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.current_channel.as_ref().map(|c| c.id) == Some(channel_id)
                {
                    let created_at = message.created_at;
                    let is_open = self.open_thread.as_ref().map(|t| t.id) == Some(thread_id);
                    if is_open && !self.thread_messages.iter().any(|m| m.id == message.id) {
                        self.thread_messages.push(message);
                    }
                    // Keep the open thread's own header counters in step too.
                    if is_open {
                        if let Some(thread) = self.open_thread.as_mut() {
                            thread.reply_count += 1;
                            thread.last_message_at = created_at;
                        }
                    }
                    if let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        thread.reply_count += 1;
                        thread.last_message_at = created_at;
                    }
                    // Keep the thread list ordered by newest activity, so the
                    // thread that just received a message moves to the top.
                    self.threads.sort_by_key(|t| {
                        (
                            std::cmp::Reverse(t.last_message_at),
                            std::cmp::Reverse(t.id),
                        )
                    });
                }
            }
            ServerEvent::ChannelCreated { server_id, channel } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && !self.channels.iter().any(|c| c.id == channel.id)
                {
                    self.channels.push(channel);
                    self.channels.sort_by_key(|c| (c.position, c.name.clone()));
                }
            }
            ServerEvent::ServerCreated { server } => {
                if !self.servers.iter().any(|s| s.id == server.id) {
                    self.servers.push(server);
                }
            }
            ServerEvent::ServerJoined { server, channels } => {
                if !self.servers.iter().any(|s| s.id == server.id) {
                    self.servers.push(server);
                }
                let _ = channels; // the join command already loaded the detail
            }
            // A server's settings changed (for example its verification
            // level): keep the cached copy in step so the UI reflects it.
            ServerEvent::ServerUpdated { server_id, server } => {
                if let Some(existing) = self.servers.iter_mut().find(|s| s.id == server_id) {
                    *existing = server.clone();
                }
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    self.current_server = Some(server);
                }
            }
            ServerEvent::MemberJoined { server_id, member } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && !self.members.iter().any(|m| m.user_id == member.user_id)
                {
                    self.members.push(member);
                }
            }
            ServerEvent::MemberRolesUpdated {
                server_id,
                user_id,
                role_ids,
            } => {
                let in_current = self.current_server.as_ref().map(|s| s.id) == Some(server_id);
                if in_current {
                    if let Some(member) = self.members.iter_mut().find(|m| m.user_id == user_id) {
                        member.role_ids = role_ids;
                    }
                    // The signed-in user's own roles changed, so their channel
                    // visibility may have changed too (ticket #44).
                    if self.session.user.as_ref().map(|u| u.id) == Some(user_id) {
                        self.net.send(Command::RefreshServerDetail { server_id });
                    }
                }
            }
            // A member was timed out: record until when so the member list can
            // show it and the timed-out member knows they are muted.
            ServerEvent::MemberTimedOut {
                server_id,
                user_id,
                expires_at,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    if let Some(member) = self.members.iter_mut().find(|m| m.user_id == user_id) {
                        member.timeout_until = Some(expires_at);
                    }
                }
            }
            // A member's timeout was removed early: clear it.
            ServerEvent::MemberTimeoutRemoved { server_id, user_id } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    if let Some(member) = self.members.iter_mut().find(|m| m.user_id == user_id) {
                        member.timeout_until = None;
                    }
                }
            }
            // A banned member is removed from the member list at once; the
            // server also closes their own sockets, so they stop receiving
            // events immediately.
            ServerEvent::MemberBanned { server_id, user_id } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    self.members.retain(|m| m.user_id != user_id);
                }
            }
            ServerEvent::MemberUnbanned { .. } => {}
            // Role changes arrive live so a member's abilities change without
            // reconnecting, and the role list stays in step with the server.
            ServerEvent::RoleCreated { server_id, role } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && !self.roles.iter().any(|r| r.id == role.id)
                {
                    self.roles.push(role);
                    self.roles = sort_roles(std::mem::take(&mut self.roles));
                }
            }
            ServerEvent::RoleUpdated { server_id, role } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    match self.roles.iter_mut().find(|r| r.id == role.id) {
                        Some(existing) => *existing = role,
                        None => {
                            self.roles.push(role);
                            self.roles = sort_roles(std::mem::take(&mut self.roles));
                        }
                    }
                    // A role's permissions changed, so channel visibility may
                    // have changed too (ticket #44).
                    self.net.send(Command::RefreshServerDetail { server_id });
                }
            }
            ServerEvent::RoleDeleted { server_id, role_id } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    self.roles.retain(|r| r.id != role_id);
                    // A stale id here would be sent back with the member's
                    // next role assignment, which the server refuses.
                    for member in &mut self.members {
                        member.role_ids.retain(|id| *id != role_id);
                    }
                    if self
                        .role_editor
                        .as_ref()
                        .and_then(|e| e.id)
                        .is_some_and(|id| id == role_id)
                    {
                        self.role_editor = None;
                    }
                }
            }
            // The channel's overrides changed (ticket #43). If the settings
            // screen is open on that channel, refresh it live.
            ServerEvent::ChannelOverridesUpdated {
                server_id,
                channel_id,
                overrides,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    if self.channel_overrides_editor.as_ref().map(|e| e.channel_id)
                        == Some(channel_id)
                    {
                        self.apply_channel_overrides(&overrides);
                    }
                    // The channel list may have changed: channels appear and
                    // disappear without reconnecting (ticket #44).
                    self.net.send(Command::RefreshServerDetail { server_id });
                }
            }
            ServerEvent::MessageReactionsUpdated {
                channel_id,
                message_id,
                reactions,
                ..
            } => {
                let in_current = self.current_channel.as_ref().map(|c| c.id) == Some(channel_id);
                if in_current {
                    if let Some(m) = self.messages.iter_mut().find(|m| m.id == message_id) {
                        m.reactions = reactions;
                    }
                }
            }
            // The files attached to a message changed: update them in place so
            // attachments appear live, then fetch any new image previews.
            ServerEvent::MessageAttachmentsUpdated {
                channel_id,
                message_id,
                attachments,
                ..
            } => {
                let in_current = self.current_channel.as_ref().map(|c| c.id) == Some(channel_id);
                if in_current {
                    if let Some(m) = self.messages.iter_mut().find(|m| m.id == message_id) {
                        m.attachments = attachments;
                    }
                    self.request_missing_previews();
                }
            }
            // Scheduled events arrive live so every member's list stays in
            // step without reloading.
            ServerEvent::EventCreated { server_id, event } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && !self.events.iter().any(|e| e.id == event.id)
                {
                    self.events.push(event);
                    self.events.sort_by_key(|e| e.starts_at);
                }
            }
            ServerEvent::EventUpdated { server_id, event } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    match self.events.iter_mut().find(|e| e.id == event.id) {
                        Some(existing) => *existing = event,
                        None => {
                            self.events.push(event);
                        }
                    }
                    self.events.sort_by_key(|e| e.starts_at);
                }
            }
            ServerEvent::EventDeleted {
                server_id,
                event_id,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    self.events.retain(|e| e.id != event_id);
                    if self
                        .event_editor
                        .as_ref()
                        .and_then(|e| e.id)
                        .is_some_and(|id| id == event_id)
                    {
                        self.event_editor = None;
                    }
                }
            }
            ServerEvent::EventInterest {
                server_id,
                event_id,
                user_id,
                interested,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    if let Some(event) = self.events.iter_mut().find(|e| e.id == event_id) {
                        if interested {
                            if !event.interested.contains(&user_id) {
                                event.interested.push(user_id);
                            }
                        } else {
                            event.interested.retain(|id| *id != user_id);
                        }
                    }
                }
            }
            // The start notice is shown as a toast so the member is told an
            // event has begun, wherever they are in the app. The server only
            // sends it to members of the event's server, so it is not tied to
            // the server that happens to be open.
            ServerEvent::EventStarting { server_id, event } => {
                self.toasts.add(Toast::new(event_start_notice(
                    &self.servers,
                    server_id,
                    &event.name,
                )));
            }
            // The onboarding questions changed: reload them so the list stays
            // in step without a manual refresh.
            ServerEvent::OnboardingUpdated { server_id } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
                    self.net.send(Command::LoadOnboarding { server_id });
                }
            }
            // The stage state changed on the server (ticket #11). Update the
            // panel if this stage is the one open.
            ServerEvent::StageState {
                server_id,
                channel_id,
                state,
            } => {
                if self.current_server.as_ref().map(|s| s.id) == Some(server_id)
                    && self.stage.as_ref().map(|s| s.channel_id) == Some(channel_id)
                {
                    self.apply_stage(state);
                }
            }
            // Direct messages arrive over the socket: show them in the open
            // conversation, if that is the one they belong to (ticket #47).
            ServerEvent::DmMessageCreated {
                conversation_id,
                message,
            } => {
                // A conversation we do not list yet (a first message from
                // someone): reload the list so it shows up (ticket #48).
                if !self.conversations.iter().any(|c| c.id == conversation_id) {
                    self.net.send(Command::LoadConversations);
                }
                if self
                    .open_conversation
                    .as_ref()
                    .map(|c| c.id)
                    .is_some_and(|id| id == conversation_id)
                {
                    self.append_dm_messages(vec![message]);
                }
            }
            // Channel permission overrides are enforced server-side; the
            // client applies them live in handle_live (ticket #43).
            // Command invocations are only sent to bots.
            ServerEvent::CommandInvoked { .. }
            | ServerEvent::MessageDeleted { .. }
            | ServerEvent::Ready => {}
            // An Activity started in a channel, or its participant list
            // changed (ticket #17). Keep the channel's running-activities
            // list and the open window in sync.
            ServerEvent::ActivityStarted {
                channel_id,
                activity,
                participants,
                ..
            } => {
                // If the open window is this Activity, refresh its
                // participant list.
                if let Some(window) = &self.activity_window {
                    if window.channel_id == channel_id && window.activity_id == activity.id {
                        window.send(WindowCommand::SetParticipants(participants.clone()));
                    }
                }
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    match self
                        .running_activities
                        .iter_mut()
                        .find(|r| r.activity.id == activity.id)
                    {
                        Some(running) => running.participants = participants,
                        None => self.running_activities.push(RunningActivity {
                            activity,
                            participants,
                        }),
                    }
                }
            }
            // A member joined an Activity that was already running (ticket
            // #17).
            ServerEvent::ActivityJoined {
                channel_id,
                activity_id,
                participants,
                ..
            } => {
                if let Some(window) = &self.activity_window {
                    if window.channel_id == channel_id && window.activity_id == activity_id {
                        window.send(WindowCommand::SetParticipants(participants.clone()));
                    }
                }
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    if let Some(running) = self
                        .running_activities
                        .iter_mut()
                        .find(|r| r.activity.id == activity_id)
                    {
                        running.participants = participants;
                    }
                }
            }
            // A member left an Activity (ticket #17).
            ServerEvent::ActivityLeft {
                channel_id,
                activity_id,
                user_id,
                ..
            } => {
                if self.current_channel.as_ref().map(|c| c.id) == Some(channel_id) {
                    if let Some(running) = self
                        .running_activities
                        .iter_mut()
                        .find(|r| r.activity.id == activity_id)
                    {
                        running.participants.retain(|p| p.user_id != user_id);
                    }
                }
            }
            // A message relayed between Activity participants (ticket #17).
            // Forward it into the open window if it belongs to it.
            ServerEvent::ActivityMessage {
                channel_id,
                activity_id,
                from,
                payload,
                ..
            } => {
                if let Some(window) = &self.activity_window {
                    if window.channel_id == channel_id && window.activity_id == activity_id {
                        window.send(WindowCommand::RelayMessage {
                            from: from.username,
                            payload,
                        });
                    }
                }
            }
        }
    }

    // -- activities (ticket #17) -----------------------------------------

    /// Open the companion window for an Activity and join it. The first
    /// member to join starts the Activity; later members join it. The server
    /// checks that the caller may view the channel before adding them as a
    /// participant (NFR-2).
    fn start_activity(&mut self, activity: &Activity) {
        let Some(channel_id) = self.current_channel.as_ref().map(|c| c.id) else {
            return;
        };
        // Close any window already open for another Activity.
        self.close_activity_window();

        let username = self
            .user
            .as_ref()
            .map(|u| u.username.clone())
            .unwrap_or_else(|| "you".to_string());
        // The participants we know of: the running list for this Activity, or
        // none. The server confirms with ActivityStarted/Joined.
        let participants: Vec<carbonis_protocol::ActivityParticipant> = self
            .running_activities
            .iter()
            .find(|r| r.activity.id == activity.id)
            .map(|r| r.participants.clone())
            .unwrap_or_default();

        // Resolve the Activity URL: the example activity is served by the
        // server at a relative path, so resolve it against the base URL.
        let url = resolve_activity_url(&self.session.server_url, &activity.url);

        let (window, out_rx) = ActivityWindow::open(
            channel_id,
            activity.id,
            format!("{} — Carbonis", activity.name),
            url,
            username,
            participants,
        );
        self.activity_window = Some(window);
        self.activity_out_rx = Some(out_rx);

        // Ask the server to add us as a participant.
        self.net.send(Command::JoinActivity {
            channel_id,
            activity_id: activity.id,
        });
    }

    /// Close the open Activity window and leave the Activity on the server.
    fn close_activity_window(&mut self) {
        if let Some(window) = self.activity_window.take() {
            let channel_id = window.channel_id;
            let activity_id = window.activity_id;
            // Dropping the window asks the window thread to exit.
            drop(window);
            self.activity_out_rx = None;
            // Tell the server to drop us as a participant.
            self.net.send(Command::LeaveActivity {
                channel_id,
                activity_id,
            });
        }
    }

    /// Drain events from the Activity window's webview: messages the web app
    /// sent are relayed to the other participants, and a closed window leaves
    /// the Activity.
    fn drain_activity_window(&mut self) {
        let mut closed = false;
        if let Some(rx) = &mut self.activity_out_rx {
            while let Ok(evt) = rx.try_recv() {
                match evt {
                    ActivityWindowEvent::Message(payload) => {
                        if let (Some(window), Some(channel)) =
                            (&self.activity_window, &self.current_channel)
                        {
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) {
                                self.net.send(Command::SendActivityMessage {
                                    channel_id: channel.id,
                                    activity_id: window.activity_id,
                                    payload: value,
                                });
                            }
                        }
                    }
                    ActivityWindowEvent::Closed => {
                        closed = true;
                        break;
                    }
                }
            }
        }
        if closed {
            self.close_activity_window();
        }
    }

    fn apply_server_detail(&mut self, detail: ServerDetail) {
        // Another server's welcome screen and form do not carry over.
        if self.current_server.as_ref().map(|s| s.id) != Some(detail.server.id) {
            self.welcome = None;
            self.welcome_editor = None;
        }
        // Opening a server returns to its channel view (ticket #47).
        self.open_conversation = None;
        self.dm_messages.clear();
        self.dm_input = String::new();
        self.current_server = Some(detail.server.clone());
        self.channels = detail.channels;
        self.members = detail.members;
        self.roles = sort_roles(detail.roles);
        self.messages.clear();
        self.has_more = false;
        self.replying_to = None;
        self.message_rects.clear();
        // Events belong to the server just opened; drop the previous server's
        // list and editor, then load the new one.
        self.events.clear();
        self.event_editor = None;
        self.confirm_delete_event = None;
        // Onboarding belongs to the server just opened too; drop the previous
        // server's state and load the new one.
        self.onboarding = None;
        self.onboarding_answers.clear();
        self.onboarding_editor = None;
        self.confirm_delete_question = None;
        self.show_welcome = false;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadEvents {
                server_id: server.id,
            });
            self.net.send(Command::LoadOnboarding {
                server_id: server.id,
            });
            self.net.send(Command::LoadWelcome {
                server_id: server.id,
            });
        }
        // Auto-open the first channel, or finish a pending search jump: open
        // the channel the result pointed at and centre it on the message.
        if let Some(hit) = self.pending_jump.take() {
            if let Some((server_id, channel_id)) = search_place_channel(&hit.place) {
                if let Some(channel) = self.channels.iter().find(|c| c.id == channel_id).cloned() {
                    self.open_channel_around(server_id, channel_id, &hit, channel);
                    return;
                }
            }
            // The channel is not visible (access removed since the search) or
            // the result is a DM; fall through to the default below.
        }
        // A voice channel is joined, not opened, so it is never the default.
        let first = self.channels.iter().find(|c| c.kind != ChannelKind::Voice);
        if let Some(first) = first.cloned() {
            self.select_channel(first);
        } else {
            self.current_channel = None;
        }
    }

    /// Apply a re-fetched server detail (ticket #44): swap in the new channel
    /// list so channels appear and disappear without reconnecting. If the open
    /// channel is no longer visible, clear its state and switch to another
    /// channel.
    fn apply_server_detail_refreshed(&mut self, detail: ServerDetail) {
        if self.current_server.as_ref().map(|s| s.id) != Some(detail.server.id) {
            return; // stale: the user moved to another server meanwhile
        }
        self.channels = detail.channels;
        // Keep the member list and roles in step too: onboarding grants a
        // role and the member list must show it right away (ticket #32).
        self.members = detail.members;
        self.roles = sort_roles(detail.roles);
        let lost = self
            .current_channel
            .as_ref()
            .is_some_and(|open| !self.channels.iter().any(|c| c.id == open.id));
        if !lost {
            return;
        }
        // The open channel is hidden now: drop its state and move on.
        self.messages.clear();
        self.has_more = false;
        self.replying_to = None;
        self.pending_attachments.clear();
        self.message_rects.clear();
        self.scroll_to_message = None;
        self.scroll_pending = false;
        self.clear_forum();
        self.clear_threads();
        // A voice channel is joined, not opened, so it is never the fallback.
        let next = self
            .channels
            .iter()
            .find(|c| c.kind != ChannelKind::Voice)
            .cloned();
        match next {
            Some(channel) => self.select_channel(channel),
            None => self.current_channel = None,
        }
    }

    /// Open `channel` and load a window of messages centred on `message_id`,
    /// then scroll to it. Used by the search jump.
    fn open_channel_around(
        &mut self,
        server_id: Uuid,
        channel_id: Uuid,
        hit: &SearchHit,
        channel: Channel,
    ) {
        // A forum has no message history: open the post the hit is in.
        if let SearchPlace::Post { post_id, .. } = &hit.place {
            self.select_channel(channel);
            self.pending_post_message = Some(*post_id);
            return;
        }
        self.clear_forum();
        self.current_channel = Some(channel);
        self.messages.clear();
        self.has_more = false;
        self.replying_to = None;
        self.message_rects.clear();
        self.net.send(Command::JumpToMessage {
            server_id,
            channel_id,
            message_id: hit.id,
        });
    }

    /// Open a search result in context: switch to its channel and centre the
    /// message. If the result is on another server, open that server first and
    /// finish the jump once its channels load.
    fn jump_to_hit(&mut self, hit: SearchHit) {
        self.view = MainView::Chat;
        let (server_id, channel_id) = match search_place_channel(&hit.place) {
            Some(ids) => ids,
            None => {
                // The direct-message screens are a separate ticket; the search
                // still lists DM messages, but they cannot be opened yet.
                self.toasts
                    .add(Toast::new("Direct messages cannot be opened yet."));
                return;
            }
        };
        if self.current_server.as_ref().map(|s| s.id) == Some(server_id) {
            match self.channels.iter().find(|c| c.id == channel_id).cloned() {
                Some(channel) => self.open_channel_around(server_id, channel_id, &hit, channel),
                // The channel is not in the list: access was removed since the
                // search ran. Tell the user instead of opening nothing.
                None => self
                    .toasts
                    .add(Toast::new("That message is no longer available.")),
            }
        } else {
            // Different server: open it; the jump finishes when it loads.
            self.pending_jump = Some(hit);
            self.net.send(Command::OpenServer { server_id });
        }
    }

    /// Put a post in the list in the chosen order, without duplicates.
    fn add_post(&mut self, post: ForumPost) {
        if !self.posts.iter().any(|p| p.id == post.id) {
            self.posts.push(post);
            sort_posts(&mut self.posts, self.post_sort);
        }
    }

    /// A reply moved a post's latest activity forward. Re-order the list so
    /// "Latest activity" brings the post to the top; "Newest" ignores it
    /// because the order does not look at activity (ticket #59).
    fn bump_post_activity(&mut self, post_id: Uuid, at: i64) {
        if let Some(post) = self.posts.iter_mut().find(|p| p.id == post_id) {
            post.last_activity_at = post.last_activity_at.max(at);
            sort_posts(&mut self.posts, self.post_sort);
        }
    }

    /// Reload the post list, if a forum channel is selected.
    fn load_posts(&mut self) {
        if let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) {
            if channel.kind == ChannelKind::Forum {
                self.net.send(Command::LoadPosts {
                    server_id: server.id,
                    channel_id: channel.id,
                    sort: self.post_sort,
                });
                self.net.send(Command::LoadTags {
                    server_id: server.id,
                    channel_id: channel.id,
                });
            }
        }
    }

    /// Drop everything belonging to the forum channel that was open.
    fn clear_forum(&mut self) {
        self.posts.clear();
        self.post_tag_filter = None;
        self.open_post = None;
        self.post_draft = None;
        self.post_draft_tags.clear();
        self.forum_tags.clear();
        self.show_tag_manager = false;
        self.new_tag_name.clear();
        self.posting = false;
        self.pending_post_message = None;
        self.post_replies.clear();
        self.post_reply_draft.clear();
    }

    /// Open a post for reading and load its replies (ticket #58).
    fn show_post(&mut self, post: ForumPost) {
        self.open_post = Some(post.clone());
        self.post_replies.clear();
        self.post_reply_draft.clear();
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadPostReplies {
                server_id: server.id,
                channel_id: post.channel_id,
                post_id: post.id,
            });
        }
    }

    /// Forget the current channel's threads (ticket #20).
    fn clear_threads(&mut self) {
        self.threads.clear();
        self.show_threads = false;
        self.open_thread = None;
        self.thread_messages.clear();
        self.thread_input.clear();
        self.new_thread = None;
    }

    /// Ask the server for the current channel's thread list (ticket #20).
    fn load_threads(&mut self) {
        if let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) {
            self.net.send(Command::LoadThreads {
                server_id: server.id,
                channel_id: channel.id,
            });
        }
    }

    /// Open a thread: switch the message view to it and load its messages
    /// (ticket #20).
    fn open_thread(&mut self, thread: Thread) {
        self.open_thread = Some(thread);
        self.thread_messages.clear();
        self.thread_input.clear();
        self.show_threads = false;
        self.load_thread_messages();
    }

    /// Leave the open thread and go back to the channel view (ticket #20).
    fn close_thread(&mut self) {
        self.open_thread = None;
        self.thread_messages.clear();
        self.thread_input.clear();
        self.load_threads();
    }

    fn load_thread_messages(&mut self) {
        if let Some(thread) = &self.open_thread {
            self.net.send(Command::LoadThreadMessages {
                thread_id: thread.id,
            });
        }
    }

    /// Send the thread composer's text (ticket #20). The message comes back
    /// over the WebSocket like every other message.
    fn send_thread_message(&mut self) {
        let content = self.thread_input.trim().to_string();
        if content.is_empty() {
            return;
        }
        if let Some(thread) = &self.open_thread {
            self.net.send(Command::SendThreadMessage {
                thread_id: thread.id,
                content,
            });
            self.thread_input.clear();
        }
    }

    fn append_messages(&mut self, mut messages: Vec<Message>) {
        messages.sort_by_key(|m| m.id);
        let last = self.messages.last().map(|m| m.id).unwrap_or(0);
        for m in messages {
            if m.id > last {
                self.messages.push(m);
            }
        }
        self.request_missing_previews();
    }

    /// Append conversation messages, keeping the list sorted and free of
    /// duplicates (ticket #47).
    fn append_dm_messages(&mut self, mut messages: Vec<ConversationMessage>) {
        messages.sort_by_key(|m| m.id);
        let last = self.dm_messages.last().map(|m| m.id).unwrap_or(0);
        for m in messages {
            if m.id > last {
                self.dm_messages.push(m);
            }
        }
    }

    /// Whether an attachment's content type is an image we can preview.
    fn is_image(&self, attachment: &Attachment) -> bool {
        attachment.content_type.starts_with("image/")
    }

    /// Ask the background task to download and decode an image attachment's
    /// preview, once. Later calls for the same attachment send nothing, so
    /// previews are never re-downloaded when messages are appended or reloaded.
    fn request_preview(&mut self, id: Uuid) {
        if self.attachment_requested.insert(id) {
            self.net.send(Command::FetchAttachmentImage { id });
        }
    }

    /// Request the previews of every image attachment in the message list that
    /// has not been requested yet (history, older pages, live messages).
    fn request_missing_previews(&mut self) {
        let missing: Vec<Uuid> = self
            .messages
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter(|a| self.is_image(a))
            .map(|a| a.id)
            .collect();
        for id in missing {
            self.request_preview(id);
        }
    }

    /// The uploaded texture for a decoded attachment preview. The texture is
    /// created the first time it is needed and reused every frame after that.
    /// `None` until the image has been decoded.
    fn attachment_texture(&mut self, ctx: &egui::Context, id: Uuid) -> Option<egui::TextureHandle> {
        if let Some(texture) = self.attachment_textures.get(&id) {
            return Some(texture.clone());
        }
        let image = self.attachment_images.get(&id)?;
        let texture = ctx.load_texture(
            format!("attachment-{id}"),
            image.clone(),
            egui::TextureOptions::LINEAR,
        );
        self.attachment_textures.insert(id, texture.clone());
        Some(texture)
    }

    fn select_channel(&mut self, channel: Channel) {
        self.current_channel = Some(channel.clone());
        self.messages.clear();
        self.has_more = false;
        // A pending reply belongs to the channel it was started in.
        self.replying_to = None;
        // So do any files uploaded but not yet sent.
        self.pending_attachments.clear();
        self.message_rects.clear();
        // A search jump highlight belongs to the channel it was started in.
        self.scroll_to_message = None;
        self.scroll_pending = false;
        // So does the follow editor and the list of follows.
        self.follow_editor = None;
        self.follows.clear();
        self.clear_forum();
        // Choosing a channel leaves any open conversation (ticket #47).
        self.open_conversation = None;
        self.dm_messages.clear();
        self.dm_input = String::new();
        // Threads belong to the channel they were started in (ticket #20).
        self.clear_threads();
        if let Some(server) = &self.current_server {
            self.net.send(Command::SelectChannel {
                server_id: server.id,
                channel_id: channel.id,
            });
        }
        self.load_posts();
        self.load_threads();
        // Activities running in this channel, and the catalog of Activities
        // that can be started here (ticket #17).
        self.running_activities.clear();
        self.net.send(Command::ListActivities);
        self.net.send(Command::ListChannelActivities {
            channel_id: channel.id,
        });
    }

    /// Ask the server for a voice access token and connect to the media
    /// server with it. The server checks join permission before issuing the
    /// token (NFR-2), so a member without Connect is refused here.
    fn join_voice(&mut self, channel: &Channel) {
        if let Some(server) = &self.current_server {
            self.net.send(Command::VoiceToken {
                server_id: server.id,
                channel_id: channel.id,
            });
        }
    }

    /// Apply a new stage state (ticket #11). Updates the panel, and if the
    /// local user's speaker status changed while connected to this stage,
    /// rejoins so the media server enforces the new publish permission: a
    /// speaker who is moved back to the audience gets a listen-only token, so
    /// they are muted for everyone.
    fn apply_stage(&mut self, stage: StageState) {
        let me = self.user.as_ref().map(|u| u.id).unwrap_or_default();
        let was_speaker = self
            .stage
            .as_ref()
            .map(|s| s.speakers.contains(&me))
            .unwrap_or(false);
        let is_speaker = stage.speakers.contains(&me);
        let connected_to_stage = self.voice.state().channel_id == Some(stage.channel_id);
        self.stage = Some(stage.clone());
        if connected_to_stage && was_speaker != is_speaker {
            if let Some(channel) = self
                .channels
                .iter()
                .find(|c| c.id == stage.channel_id)
                .cloned()
            {
                self.join_voice(&channel);
            }
        }
    }

    /// The screen share controls in the voice panel and the list of shares in
    /// the channel (ticket #28). Sharing is offered only when the server said
    /// the user may stream here.
    fn ui_screen_share_controls(&mut self, ui: &mut Ui, state: &VoiceState) {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if state.sharing {
                if ui
                    .add(Button::tonal("Stop sharing"))
                    .on_hover_text("End your screen share for everyone")
                    .clicked()
                {
                    self.voice.stop_share();
                }
            } else if state.can_stream
                && ui
                    .add(Button::tonal("Share screen"))
                    .on_hover_text("Show a screen or window to the channel")
                    .clicked()
            {
                self.screen_picker = Some(screen::list_targets());
            }
        });
        if state.sharing {
            ui.label(RichText::new("You are sharing your screen").small().weak());
        }
        for share in state.screen_shares.iter().filter(|s| !s.is_self) {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} is sharing", share.sharer)).small());
                if self.watching.contains(&share.identity) {
                    if ui.add(Button::tonal("Stop watching")).clicked() {
                        self.watching.remove(&share.identity);
                    }
                } else if ui.add(Button::tonal("Watch")).clicked() {
                    self.watching.insert(share.identity.clone());
                }
            });
        }
        if let Some(err) = &state.error {
            ui.label(RichText::new(err).small().color(GLASS_COLORS.error));
        }
    }

    /// Opens the "Stream a game" dialog with the windows that can be picked
    /// (ticket #29).
    fn open_stream_dialog(&mut self) {
        let (windows, list_error) = match stream::list_windows() {
            Ok(windows) => (windows, None),
            Err(err) => (Vec::new(), Some(err)),
        };
        self.stream_dialog = Some(StreamDialog {
            window: None,
            fps: stream::FRAME_RATES[1],
            windows,
            list_error,
        });
    }

    /// The picture of the stream being watched (ticket #29). The texture is
    /// only re-uploaded when a new frame has arrived.
    fn ui_watched_stream(&mut self, ui: &mut Ui) {
        let Some((seq, image)) = self.voice.watched_frame() else {
            ui.label(RichText::new("Waiting for the stream…").small().weak());
            return;
        };
        let up_to_date = self.watch_texture.as_ref().is_some_and(|(s, _)| *s == seq);
        if !up_to_date {
            let image = (*image).clone();
            let handle = match self.watch_texture.take() {
                Some((_, mut handle)) => {
                    handle.set(image, egui::TextureOptions::LINEAR);
                    handle
                }
                None => {
                    ui.ctx()
                        .load_texture("watched-stream", image, egui::TextureOptions::LINEAR)
                }
            };
            self.watch_texture = Some((seq, handle));
        }
        if let Some((_, handle)) = &self.watch_texture {
            ui.add(egui::Image::new(handle).max_width(ui.available_width()));
        }
    }

    /// Tell a timed-out member why they cannot be heard in voice (ticket #51).
    /// The server refuses their join and silences them; this is the reason.
    fn ui_voice_timeout_notice(&self, ui: &mut Ui) {
        if self.my_timeout_until().is_some() {
            ui.label(
                RichText::new(
                    "You are timed out in this server, so others cannot hear you in voice.",
                )
                .small()
                .color(GLASS_COLORS.error),
            );
        }
    }

    /// The source picker and the watched screen windows (ticket #28).
    fn ui_screen_share_windows(&mut self, ctx: &egui::Context) {
        if let Some(listing) = self.screen_picker.clone() {
            let mut open = true;
            let mut chosen = None;
            egui::Window::new("Share your screen")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| match &listing {
                    Ok(targets) => {
                        ui.label("Choose a screen or window to share with the channel:");
                        for target in targets {
                            if ui.button(target.label()).clicked() {
                                chosen = Some(target.clone());
                            }
                        }
                    }
                    Err(err) => {
                        ui.label(RichText::new(err).color(Color32::from_rgb(0xF2, 0xB8, 0xB5)));
                    }
                });
            if let Some(target) = chosen {
                self.voice.start_share(target);
                self.screen_picker = None;
            } else if !open {
                self.screen_picker = None;
            }
        }

        let state = self.voice.state();
        let shares: Vec<_> = state
            .screen_shares
            .iter()
            .filter(|s| !s.is_self)
            .cloned()
            .collect();
        // A share that ended is no longer watched; a new one starts hidden.
        self.watching
            .retain(|id| shares.iter().any(|s| &s.identity == id));

        let mut stop_watching = Vec::new();
        for share in shares
            .iter()
            .filter(|s| self.watching.contains(&s.identity))
        {
            if let Some(frame) = self.voice.share_frame(&share.identity) {
                let is_new = self
                    .share_textures
                    .get(&share.identity)
                    .is_none_or(|(shown, _)| !Arc::ptr_eq(shown, &frame));
                if is_new {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    match self.share_textures.get_mut(&share.identity) {
                        Some((shown, tex)) => {
                            tex.set(image, egui::TextureOptions::LINEAR);
                            *shown = Arc::clone(&frame);
                        }
                        None => {
                            let tex = ctx.load_texture(
                                format!("screen-share-{}", share.identity),
                                image,
                                egui::TextureOptions::LINEAR,
                            );
                            self.share_textures
                                .insert(share.identity.clone(), (Arc::clone(&frame), tex));
                        }
                    }
                }
            }
            let Some((_, tex)) = self.share_textures.get(&share.identity) else {
                continue;
            };
            // Show the screen at its own size, scaled down to fit the window.
            let native = tex.resolution_vec2();
            let scale = (960.0 / native.x).min(600.0 / native.y).min(1.0);
            let mut open = true;
            egui::Window::new(format!("{}'s screen", share.sharer))
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.add(egui::Image::new(tex).fit_to_exact_size(native * scale));
                    if ui.button("Stop watching").clicked() {
                        stop_watching.push(share.identity.clone());
                    }
                });
            if !open {
                stop_watching.push(share.identity.clone());
            }
        }
        for identity in stop_watching {
            self.watching.remove(&identity);
        }
    }

    /// The panel shown under the voice channel list while connected: who is
    /// in the channel, who is speaking, and the mute/deafen/disconnect
    /// controls.
    fn ui_voice_panel(&mut self, ui: &mut Ui) {
        let state = self.voice.state();
        let Some(channel_id) = state.channel_id else {
            // Not connected: say why a join is refused, then surface the last
            // join error, if any.
            self.ui_voice_timeout_notice(ui);
            if let Some(err) = state.error {
                ui.add_space(6.0);
                ui.label(RichText::new(err).small().color(GLASS_COLORS.error));
            }
            // The setting can be changed before joining as well; it is kept.
            self.ui_noise_suppression(ui, state.noise_suppression);
            return;
        };
        let channel_name = self
            .channels
            .iter()
            .find(|c| c.id == channel_id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "Voice".to_string());

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Voice: {channel_name}"))
                    .small()
                    .strong(),
            );
            let status = match state.status {
                VoiceStatus::Connecting => "connecting…",
                VoiceStatus::Connected => "connected",
                VoiceStatus::Disconnected => "",
            };
            ui.label(RichText::new(status).small().weak());
        });
        self.ui_voice_timeout_notice(ui);

        // Participants: the local user first, then everyone else. Speaking
        // participants are highlighted in the brand colour.
        for p in &state.participants {
            let name = if p.is_self {
                format!("{} (you)", p.name)
            } else {
                p.name.clone()
            };
            let mut text = RichText::new(name).small();
            if p.speaking {
                text = text.color(BRAND).strong();
            }
            ui.horizontal(|ui| {
                ui.label(text);
                if p.muted {
                    ui.label(RichText::new("(muted)").small().weak());
                }
                if p.streaming {
                    ui.label(RichText::new("(streaming)").small().weak());
                }
            });
            // Per-user receive volume: how loudly *this* listener hears that
            // participant. Only for other people; your own voice is not
            // attenuated for yourself.
            if !p.is_self {
                let mut volume = p.volume;
                let resp = ui.add(
                    Slider::new(&mut volume, VOLUME_MIN..=VOLUME_MAX, "Volume")
                        .step(0.05)
                        .format(|v| format!("{}%", (v * 100.0).round() as i32)),
                );
                if resp.changed() {
                    self.voice.set_volume(p.identity.clone(), volume);
                }
            }
            // Viewers pick whose stream to watch; one at a time (ticket #29).
            if p.streaming && !p.is_self {
                let watching_this = state.watching.as_deref() == Some(p.identity.as_str());
                if watching_this {
                    if ui.add(Button::tonal("Stop watching")).clicked() {
                        self.voice.stop_watching();
                    }
                } else if ui.add(Button::tonal("Watch stream")).clicked() {
                    self.voice.watch(p.identity.clone());
                }
            }
        }

        // The stream being watched, shown under the participants (ticket #29).
        if state.watching.is_some() {
            self.ui_watched_stream(ui);
        } else {
            self.watch_texture = None;
        }

        // Webcam video (ticket #9): everyone else's cameras, in a grid.
        self.ui_video_grid(ui, &state.videos);

        // The controls wrap so they never overflow the narrow sidebar: Mute
        // and Deafen share a row when they fit, Disconnect gets its own row.
        ui.add_space(4.0);
        // A listen-only member (no Speak, or a stage audience member) has no
        // microphone to mute, so Mute is not offered (ticket #54).
        if state.listen_only {
            ui.label(
                RichText::new("Listen only: you can hear others but not speak.")
                    .small()
                    .weak(),
            );
        }
        ui.horizontal_wrapped(|ui| {
            if !state.listen_only {
                let mute_label = if state.muted { "Unmute" } else { "Mute" };
                if ui
                    .add(Button::tonal(mute_label))
                    .on_hover_text("Stop others hearing you")
                    .clicked()
                {
                    self.voice.set_muted(!state.muted);
                }
            }
            let deafen_label = if state.deafened { "Undeafen" } else { "Deafen" };
            if ui
                .add(Button::tonal(deafen_label))
                .on_hover_text("Stop hearing others")
                .clicked()
            {
                self.voice.set_deafened(!state.deafened);
            }
            // Noise suppression is applied to the user's microphone before it
            // is sent, so listeners hear the difference right away. The choice
            // is kept between restarts.
            let enabled = state.noise_suppression;
            self.ui_noise_suppression(ui, enabled);
        });
        // Camera (ticket #9). Without the Video permission the button is
        // disabled: the server would refuse the publish anyway.
        ui.horizontal_wrapped(|ui| {
            let camera_label = if state.camera_on {
                "Camera off"
            } else {
                "Camera on"
            };
            let hover = if state.can_publish_video {
                "Show your webcam to the call"
            } else {
                "Your role does not allow sharing video in this channel"
            };
            let button = ui
                .add_enabled(state.can_publish_video, Button::tonal(camera_label))
                .on_hover_text(hover);
            if button.clicked() {
                self.voice.set_camera(!state.camera_on);
            }
        });
        if let Some(err) = &state.camera_error {
            ui.label(RichText::new(err).small().color(GLASS_COLORS.error));
        }
        if ui.add(Button::tonal("Disconnect")).clicked() {
            self.voice.leave();
        }
        self.ui_screen_share_controls(ui, &state);

        // Game streaming (ticket #29): share a running game's window into the
        // call. Only members the server let stream see the control.
        if state.can_stream {
            ui.add_space(4.0);
            match &state.streaming {
                Some(info) => {
                    ui.label(
                        RichText::new(format!("Streaming {} at {} fps", info.title, info.fps))
                            .small(),
                    );
                    ui.label(RichText::new(stream::SHARE_AUDIO_NOTE).small().weak());
                    if ui.add(Button::tonal("Stop streaming")).clicked() {
                        self.voice.stop_stream();
                    }
                }
                None => {
                    if ui.add(Button::tonal("Stream a game")).clicked() {
                        self.open_stream_dialog();
                    }
                }
            }
        }
        if let Some(err) = &state.stream_error {
            ui.label(RichText::new(err).small().color(GLASS_COLORS.error));
        }

        // Push-to-talk hint (ticket #26): tell the user the key is live while
        // the mode is on, so they know the microphone is gated by the key.
        if self.ptt.state().enabled {
            let key_label = if self.session.voice_ptt_key.is_empty() {
                "no key bound".to_string()
            } else {
                ptt::format_hotkey(&self.session.voice_ptt_key)
            };
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("Push-to-talk: hold {key_label} to talk"))
                    .small()
                    .weak(),
            );
        }
    }

    /// The grid of other participants' webcam video (ticket #9). Two tiles
    /// per row when the sidebar is wide enough, one otherwise. A tile shows a
    /// placeholder until its first frame arrives.
    fn ui_video_grid(&mut self, ui: &mut Ui, videos: &[VoiceVideo]) {
        // Drop the textures of anyone whose camera is off now.
        self.voice_textures
            .retain(|identity, _| videos.iter().any(|v| &v.identity == identity));
        if videos.is_empty() {
            return;
        }
        let columns = if ui.available_width() >= 260.0 { 2 } else { 1 };
        let spacing = ui.spacing().item_spacing.x;
        let tile_width = (ui.available_width() - spacing * (columns as f32 - 1.0)) / columns as f32;
        let tile_size = Vec2::new(tile_width, tile_width * 0.75);

        ui.add_space(6.0);
        for row in videos.chunks(columns) {
            ui.horizontal(|ui| {
                for video in row {
                    self.ui_video_tile(ui, video, tile_size);
                }
            });
        }
        ui.add_space(4.0);
    }

    /// One participant's video tile: the newest frame, scaled to fit, with
    /// their name under it.
    fn ui_video_tile(&mut self, ui: &mut Ui, video: &VoiceVideo, size: Vec2) {
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        ui.painter()
            .rect_filled(rect, 4.0, Color32::from_rgb(0x12, 0x12, 0x14));

        // Upload a texture only when a newer frame has arrived.
        if let Some(frame) = video.frame.lock().unwrap().as_ref() {
            let seen = self
                .voice_textures
                .get(&video.identity)
                .map(|(seq, _)| *seq);
            if seen != Some(frame.seq) {
                let options = egui::TextureOptions::LINEAR;
                match self.voice_textures.get_mut(&video.identity) {
                    Some((seq, handle)) => {
                        handle.set(frame.image.clone(), options);
                        *seq = frame.seq;
                    }
                    None => {
                        let handle = ui.ctx().load_texture(
                            format!("video-{}", video.identity),
                            frame.image.clone(),
                            options,
                        );
                        self.voice_textures
                            .insert(video.identity.clone(), (frame.seq, handle));
                    }
                }
            }
        }

        match self.voice_textures.get(&video.identity) {
            Some((_, handle)) => {
                let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter().image(handle.id(), rect, uv, Color32::WHITE);
            }
            None => {
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Connecting video…",
                    FontId::proportional(12.0),
                    Color32::GRAY,
                );
            }
        }
        ui.painter().text(
            rect.left_bottom() + Vec2::new(6.0, -6.0),
            Align2::LEFT_BOTTOM,
            &video.name,
            FontId::proportional(12.0),
            Color32::WHITE,
        );
    }

    /// Handles push-to-talk input (ticket #26).
    ///
    /// Two jobs:
    /// - While the voice settings dialog is capturing a key, bind the next key
    ///   press to it.
    /// - When the system does not allow global hotkeys (Wayland), fall back to
    ///   watching the app's own key events, so push-to-talk still works while
    ///   the window is focused.
    fn handle_ptt_input(&mut self, ctx: &egui::Context) {
        // Collect this frame's key events once.
        let events: Vec<egui::Event> = ctx.input(|i| i.events.clone());

        if self.ptt_capturing {
            for event in &events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } = event
                {
                    if *key == egui::Key::Escape {
                        // Escape cancels the capture.
                        self.ptt_capturing = false;
                        return;
                    }
                    if ptt::is_modifier_key(*key) {
                        // A bare modifier cannot be the key; wait for a real
                        // key press (its modifiers are picked up below).
                        continue;
                    }
                    let Some(code) = ptt::egui_key_to_code(*key) else {
                        self.toasts
                            .add(Toast::new("That key cannot be used for push-to-talk."));
                        continue;
                    };
                    let hotkey =
                        global_hotkey::hotkey::HotKey::new(ptt::egui_modifiers(*modifiers), code);
                    // Register system-wide when the platform allows it.
                    let mut registered = true;
                    if let Some(hotkeys) = self.ptt_hotkeys.as_mut() {
                        match hotkeys.set_key(hotkey) {
                            Ok(()) => self.ptt_error = None,
                            Err(e) => {
                                self.ptt_error = Some(e);
                                registered = false;
                            }
                        }
                    }
                    if registered {
                        self.session.voice_ptt_key = hotkey.to_string();
                        self.session.save();
                    }
                    self.ptt_capturing = false;
                    return;
                }
            }
            return;
        }

        // Fallback for platforms without global hotkeys (Wayland): watch the
        // app's own key events while push-to-talk is on.
        if self.ptt_hotkeys.is_some() || !self.ptt.state().enabled {
            return;
        }
        let Ok(bound) = self
            .session
            .voice_ptt_key
            .parse::<global_hotkey::hotkey::HotKey>()
        else {
            return;
        };
        for event in &events {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed,
                repeat: false,
                modifiers,
                ..
            } = event
            {
                let physical = physical_key.unwrap_or(*key);
                if ptt::egui_key_to_code(physical) == Some(bound.key)
                    && ptt::egui_modifiers(*modifiers).unwrap_or_default() == bound.mods
                {
                    self.ptt.set_pressed(*pressed);
                }
            }
        }
    }

    /// The voice settings dialog (ticket #26): push-to-talk mode and its key.
    fn ui_voice_settings(&mut self, ui: &mut Ui) {
        let mut open = self.voice_settings_open;
        let mut set_enabled = None;
        let mut start_capture = false;
        let mut clear_key = false;
        let answer = Dialog::new(&mut open, "Voice settings")
            .action("Done", ())
            .show_with(ui, |ui| {
                ui.add_space(4.0);

                // Push-to-talk mode toggle.
                let mut enabled = self.session.voice_ptt_enabled;
                if ui
                    .add(Checkbox::new(
                        &mut enabled,
                        "Push-to-talk (send my microphone only while the key is held)",
                    ))
                    .changed()
                {
                    set_enabled = Some(enabled);
                }

                ui.add_space(8.0);

                // The bound key.
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Push-to-talk key:").strong());
                    let key_label = if self.session.voice_ptt_key.is_empty() {
                        "Not set".to_string()
                    } else {
                        ptt::format_hotkey(&self.session.voice_ptt_key)
                    };
                    ui.label(RichText::new(key_label).monospace());
                    let capture_label = if self.ptt_capturing {
                        "Press a key… (Esc cancels)"
                    } else {
                        "Change key"
                    };
                    if ui.add(Button::tonal(capture_label)).clicked() {
                        start_capture = true;
                    }
                    if !self.session.voice_ptt_key.is_empty()
                        && ui
                            .add(Button::text("Clear"))
                            .on_hover_text("Remove the push-to-talk key")
                            .clicked()
                    {
                        clear_key = true;
                    }
                });

                // Platform note: global hotkeys may not be available under
                // some Wayland compositors. Say so where that is the case.
                if self.ptt_hotkeys.is_none() {
                    ui.add_space(8.0);
                    let note = if ptt::is_wayland() {
                        "This session runs under Wayland, which does not allow global hotkeys. \
                         Push-to-talk only works while the Carbonis window is focused."
                    } else {
                        "The system does not allow global hotkeys here, so push-to-talk only \
                         works while the Carbonis window is focused."
                    };
                    ui.colored_label(Color32::from_rgb(0xF2, 0xB8, 0xB5), note);
                } else if let Some(err) = &self.ptt_error {
                    ui.add_space(8.0);
                    ui.colored_label(Color32::from_rgb(0xF2, 0xB8, 0xB5), err);
                }
            });
        if answer.is_some() || !open {
            self.voice_settings_open = false;
            self.ptt_capturing = false;
        }

        if let Some(enabled) = set_enabled {
            self.session.voice_ptt_enabled = enabled;
            self.session.save();
            self.ptt.set_enabled(enabled);
            // With no key bound, turning the mode on would mute the
            // microphone forever; say so.
            if enabled && self.session.voice_ptt_key.is_empty() {
                self.toasts.add(Toast::new(
                    "Set a push-to-talk key below, or your microphone stays muted.",
                ));
            }
        }
        if start_capture {
            self.ptt_capturing = true;
        }
        if clear_key {
            self.session.voice_ptt_key.clear();
            self.session.save();
            if let Some(hotkeys) = self.ptt_hotkeys.as_mut() {
                hotkeys.clear();
            }
        }
    }

    /// The noise suppression toggle. It is applied to the user's microphone
    /// before the audio is sent, so listeners hear the difference immediately,
    /// and the choice is kept between restarts.
    fn ui_noise_suppression(&mut self, ui: &mut Ui, enabled: bool) {
        let label = if enabled {
            "Noise suppression: on"
        } else {
            "Noise suppression: off"
        };
        if ui
            .add(Button::tonal(label))
            .on_hover_text("Reduce background noise on your microphone")
            .clicked()
        {
            let next = !enabled;
            self.voice.set_noise_suppression(next);
            self.session.noise_suppression = next;
            self.session.save();
        }
    }

    /// Resolve a user id to a display name from the loaded member list, so the
    /// stage panel can show who is on stage and who has their hand raised.
    fn member_name(&self, user_id: Uuid) -> String {
        if let Some(user) = &self.user {
            if user.id == user_id {
                return format!("{} (you)", user.username);
            }
        }
        self.members
            .iter()
            .find(|m| m.user_id == user_id)
            .map(|m| m.username.clone())
            .unwrap_or_else(|| user_id.to_string()[..8].to_string())
    }

    /// The panel shown for the open stage channel (ticket #11): the topic, the
    /// speaker list, the audience list with raised hands, and the controls.
    ///
    /// Audience members can raise a hand and join the stage as a listener;
    /// only members holding the Manage Stage permission see the moderator
    /// controls (invite / move back / start / end). The server enforces both,
    /// so hiding the buttons here is presentation only (NFR-2).
    fn ui_stage_panel(&mut self, ui: &mut Ui) {
        let Some(channel) = self.current_channel.clone() else {
            return;
        };
        if channel.kind != ChannelKind::Stage {
            return;
        }
        let Some(server) = self.current_server.clone() else {
            return;
        };
        // Make sure the state is loaded for this channel.
        if self.stage.as_ref().map(|s| s.channel_id) != Some(channel.id) {
            self.net.send(Command::LoadStage {
                server_id: server.id,
                channel_id: channel.id,
            });
            return;
        }
        let stage = self.stage.clone().unwrap();
        let me = self.user.as_ref().map(|u| u.id).unwrap_or_default();
        let i_am_speaker = stage.speakers.contains(&me);
        let my_hand_up = stage.raised_hands.contains(&me);
        let can_manage = self.my_permissions().implies(Permissions::MANAGE_STAGE);
        let connected = self.voice.state().channel_id == Some(channel.id);

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Stage: {}", channel.name))
                    .small()
                    .strong(),
            );
            if stage.started {
                ui.label(RichText::new("live").small().color(BRAND).strong());
            }
        });
        if let Some(topic) = &stage.topic {
            ui.label(RichText::new(topic).small().weak());
        }

        // Speakers first.
        ui.add_space(4.0);
        ui.label(RichText::new("ON STAGE").small().weak());
        if stage.speakers.is_empty() {
            ui.label(RichText::new("No speakers yet.").small().weak());
        }
        for speaker in &stage.speakers {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(self.member_name(*speaker))
                        .small()
                        .color(BRAND),
                );
                if can_manage
                    && *speaker != me
                    && ui
                        .add(Button::tonal("Move to audience"))
                        .on_hover_text("Take this speaker off the stage")
                        .clicked()
                {
                    self.net.send(Command::SetStageSpeaker {
                        server_id: server.id,
                        channel_id: channel.id,
                        user_id: *speaker,
                        speak: false,
                    });
                }
            });
        }

        // Audience with raised hands.
        ui.add_space(4.0);
        ui.label(RichText::new("AUDIENCE").small().weak());
        if stage.raised_hands.is_empty() {
            ui.label(RichText::new("No raised hands.").small().weak());
        }
        for hand in &stage.raised_hands {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("✋ {}", self.member_name(*hand))).small());
                if can_manage
                    && ui
                        .add(Button::tonal("Invite"))
                        .on_hover_text("Invite this member on stage")
                        .clicked()
                {
                    self.net.send(Command::SetStageSpeaker {
                        server_id: server.id,
                        channel_id: channel.id,
                        user_id: *hand,
                        speak: true,
                    });
                }
            });
        }

        // The local member's own controls.
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if !connected {
                if ui
                    .add(Button::tonal("Join stage"))
                    .on_hover_text("Connect to listen")
                    .clicked()
                {
                    self.join_voice(&channel);
                }
            } else {
                if ui.add(Button::tonal("Leave")).clicked() {
                    self.voice.leave();
                }
            }
            if !i_am_speaker {
                let hand_label = if my_hand_up {
                    "Lower hand"
                } else {
                    "Raise hand"
                };
                if ui
                    .add(Button::tonal(hand_label))
                    .on_hover_text("Ask to speak")
                    .clicked()
                {
                    self.net.send(Command::SetStageHand {
                        server_id: server.id,
                        channel_id: channel.id,
                        raised: !my_hand_up,
                    });
                }
            }
        });

        // Moderator controls: start or end the stage with a topic.
        if can_manage {
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(RichText::new("MODERATE").small().weak());
            if stage.started {
                if ui
                    .add(Button::tonal("End stage"))
                    .on_hover_text("End the current talk")
                    .clicked()
                {
                    self.net.send(Command::EndStage {
                        server_id: server.id,
                        channel_id: channel.id,
                    });
                }
            } else {
                ui.horizontal(|ui| {
                    ui.add(
                        TextField::new(&mut self.stage_topic_draft, "Topic")
                            .hint("What is this talk about?"),
                    );
                });
                let topic = self.stage_topic_draft.trim().to_string();
                if ui
                    .add(Button::tonal("Start stage"))
                    .on_hover_text("Begin the talk with this topic")
                    .clicked()
                    && !topic.is_empty()
                {
                    self.net.send(Command::StartStage {
                        server_id: server.id,
                        channel_id: channel.id,
                        topic,
                    });
                    self.stage_topic_draft.clear();
                }
            }
        }
    }

    /// Open the follow dialog for the announcement channel currently open,
    /// loading the channels it is already followed into.
    fn open_follows(&mut self) {
        let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) else {
            return;
        };
        if channel.kind != ChannelKind::Announcement {
            return;
        }
        self.follows.clear();
        // The target servers' channels are loaded fresh each time the dialog
        // opens, so the picker never shows a stale list.
        self.follow_target_channels.clear();
        self.follow_editor = Some(FollowEditor {
            source_server_id: server.id,
            source_channel_id: channel.id,
            // Nothing picked yet; the dialog starts with the server list.
            target_server_id: Uuid::nil(),
            target_channel_id: Uuid::nil(),
        });
        self.net.send(Command::LoadFollows {
            source_server_id: server.id,
            source_channel_id: channel.id,
        });
    }

    fn reset_to_auth(&mut self) {
        self.user = None;
        self.screen = Screen::Auth;
        // Leave any voice channel before the session goes away.
        self.voice.leave();
        // Drop the stored session so a restart after sign-out shows a clean
        // sign-in screen instead of restoring the now-deleted token.
        self.session.clear_token();
        self.session.save();
        self.servers.clear();
        self.current_server = None;
        self.channels.clear();
        self.members.clear();
        self.roles.clear();
        self.current_channel = None;
        self.messages.clear();
        self.input.clear();
        self.slash_commands = None;
        self.running_commands.clear();
        self.replying_to = None;
        self.message_rects.clear();
        self.view = MainView::Chat;
        self.role_editor = None;
        self.confirm_delete_role = None;
        self.events.clear();
        self.event_editor = None;
        self.confirm_delete_event = None;
        self.onboarding = None;
        self.onboarding_answers.clear();
        self.onboarding_editor = None;
        self.confirm_delete_question = None;
        self.show_welcome = false;
        self.welcome = None;
        self.welcome_editor = None;
        self.follow_target_channels.clear();
        self.clear_forum();
        self.ws_connected = false;
        self.password.clear();
    }

    // -- permissions ------------------------------------------------------

    /// The permissions the signed-in user holds on the current server: the
    /// union of their roles' permissions, plus everything for the owner.
    ///
    /// This mirrors the server's own check so the UI can hide what would be
    /// refused. The server still decides; this is only for the interface.
    fn my_permissions(&self) -> Permissions {
        let mut perms = Permissions::default();
        let (Some(user), Some(server)) = (&self.user, &self.current_server) else {
            return perms;
        };
        if server.owner_id == user.id {
            return Permissions::ADMINISTRATOR;
        }
        let mine: Vec<Uuid> = self
            .members
            .iter()
            .find(|m| m.user_id == user.id)
            .map(|m| m.role_ids.clone())
            .unwrap_or_default();
        for role in &self.roles {
            // The managed `@everyone` role applies to every member; the rest
            // only when assigned.
            if role.managed || mine.contains(&role.id) {
                perms |= role.permissions;
            }
        }
        perms
    }

    /// Whether the role-management screen may be shown at all. Gating it here
    /// keeps the 403s the server returns out of the interface.
    fn can_manage_roles(&self) -> bool {
        self.my_permissions().implies(Permissions::MANAGE_ROLES)
    }

    /// Whether the server-settings screen may be shown at all. Gating it here
    /// keeps the 403s the server returns out of the interface.
    fn can_manage_server(&self) -> bool {
        self.my_permissions().implies(Permissions::MANAGE_SERVER)
    }

    fn can_view_audit_log(&self) -> bool {
        self.my_permissions().implies(Permissions::VIEW_AUDIT_LOG)
    }

    fn load_audit_log(&self, before: Option<i64>) {
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadAuditLog {
                server_id: server.id,
                before,
            });
        }
    }

    /// Whether the caller may time out `member`.
    ///
    /// Mirrors the server's rule: the caller needs the timeout permission and
    /// must outrank the target, who must not be the owner. The server decides
    /// for real; this only keeps the interface honest.
    fn can_timeout(&self, member: &Member) -> bool {
        let Some(user) = &self.user else {
            return false;
        };
        if member.user_id == user.id {
            return false;
        }
        if !self.my_permissions().implies(Permissions::TIMEOUT_MEMBERS) {
            return false;
        }
        let Some(server) = &self.current_server else {
            return false;
        };
        // The owner is untouchable, even by another owner.
        if member.user_id == server.owner_id {
            return false;
        }
        if server.owner_id == user.id {
            return true;
        }
        let theirs = self
            .roles
            .iter()
            .filter(|r| member.role_ids.contains(&r.id))
            .map(|r| r.position)
            .max()
            .unwrap_or(i64::MIN);
        theirs < self.my_highest_position()
    }

    /// The signed-in user's own timeout on the current server, if it is still
    /// running. A `timeout_until` in the past counts as no timeout.
    fn my_timeout_until(&self) -> Option<i64> {
        let me = self.user.as_ref()?.id;
        let until = self
            .members
            .iter()
            .find(|m| m.user_id == me)
            .and_then(|m| m.timeout_until)?;
        active_timeout(until)
    }

    /// Whether the caller may create and edit events on the current server.
    /// Gating the event controls here keeps the 403s the server returns out of
    /// the interface; the server still decides.
    fn can_manage_events(&self) -> bool {
        self.my_permissions().implies(Permissions::MANAGE_EVENTS)
    }

    /// The reason the caller cannot post in `server`, if any.
    ///
    /// Mirrors the server's verification check so a member who does not meet
    /// the level is told why before they try to post. The server still decides;
    /// this is only for the interface.
    fn verification_block_reason(&self, server: &Server) -> Option<String> {
        let user = self.user.as_ref()?;
        if server.verification_level == VerificationLevel::None {
            return None;
        }
        // The owner is always exempt.
        if server.owner_id == user.id {
            return None;
        }
        // A member who holds a role is exempt: assigning a role is an explicit
        // act of trust by the owner or a moderator.
        let holds_role = self
            .members
            .iter()
            .find(|m| m.user_id == user.id)
            .map(|m| !m.role_ids.is_empty())
            .unwrap_or(false);
        if holds_role {
            return None;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let required_ms = server.verification_duration_secs.saturating_mul(1000);
        match server.verification_level {
            VerificationLevel::AccountAge => {
                let age_ms = now.saturating_sub(user.created_at);
                if age_ms < required_ms {
                    Some(format!(
                        "You cannot post yet: this server requires accounts to be at least {} old.",
                        format_duration(server.verification_duration_secs)
                    ))
                } else {
                    None
                }
            }
            VerificationLevel::Membership => {
                let joined_at = self
                    .members
                    .iter()
                    .find(|m| m.user_id == user.id)
                    .map(|m| m.joined_at)?;
                let member_ms = now.saturating_sub(joined_at);
                if member_ms < required_ms {
                    Some(format!(
                        "You cannot post yet: this server requires members to be here for at least {}.",
                        format_duration(server.verification_duration_secs)
                    ))
                } else {
                    None
                }
            }
            VerificationLevel::None => None,
        }
    }

    /// The position of the caller's highest role, or `i64::MIN` when they have
    /// none. Roles at or above it are out of reach, exactly as the server
    /// enforces.
    fn my_highest_position(&self) -> i64 {
        let Some(user) = &self.user else {
            return i64::MIN;
        };
        let Some(server) = &self.current_server else {
            return i64::MIN;
        };
        if server.owner_id == user.id {
            return i64::MAX;
        }
        let mine: Vec<Uuid> = self
            .members
            .iter()
            .find(|m| m.user_id == user.id)
            .map(|m| m.role_ids.clone())
            .unwrap_or_default();
        self.roles
            .iter()
            .filter(|r| mine.contains(&r.id))
            .map(|r| r.position)
            .max()
            .unwrap_or(i64::MIN)
    }

    /// The names of a member's roles, highest position first. `@everyone` is
    /// left out: it applies to everyone and would only add noise.
    fn role_names_for(&self, member: &Member) -> Vec<String> {
        let mut names: Vec<(i64, String)> = self
            .roles
            .iter()
            .filter(|r| !r.managed && member.role_ids.contains(&r.id))
            .map(|r| (r.position, r.name.clone()))
            .collect();
        names.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        names.into_iter().map(|(_, name)| name).collect()
    }

    /// Open the role-management screen.
    fn open_roles(&mut self) {
        self.view = MainView::Roles;
        self.role_editor = None;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadRoles {
                server_id: server.id,
            });
        }
    }

    /// Open the channel-settings screen for one channel (ticket #43). The
    /// editor is built when the stored overrides arrive.
    fn open_channel_overrides(&mut self, channel_id: Uuid) {
        self.view = MainView::ChannelOverrides;
        self.channel_overrides_editor = None;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadChannelOverrides {
                server_id: server.id,
                channel_id,
            });
        }
    }

    /// Build or refresh the channel-settings editor from the stored overrides
    /// (ticket #43). One row per role in the server, in the order the roles
    /// screen shows them; a role the caller may not manage gets its selects
    /// disabled.
    fn apply_channel_overrides(&mut self, overrides: &[ChannelOverride]) {
        let Some(channel_id) = self.current_channel.as_ref().map(|c| c.id) else {
            return;
        };
        let highest = self.my_highest_position();
        let owner = self
            .current_server
            .as_ref()
            .map(|s| self.user.as_ref().map(|u| u.id) == Some(s.owner_id))
            .unwrap_or(false);
        let rows = self
            .roles
            .iter()
            .map(|role| {
                let manageable = owner || role.position < highest;
                let mut states = vec![OverrideState::Inherit; CHANNEL_PERMISSION_BITS.len()];
                for entry in overrides.iter().filter(|o| o.role_id == role.id) {
                    if let Some(i) = CHANNEL_PERMISSION_BITS
                        .iter()
                        .position(|(bit, _)| *bit == entry.permission)
                    {
                        states[i] = entry.state;
                    }
                }
                OverrideRow {
                    role_id: role.id,
                    role_name: role.name.clone(),
                    manageable,
                    states,
                }
            })
            .collect();
        self.channel_overrides_editor = Some(ChannelOverridesEditor { channel_id, rows });
    }

    /// Open the server-settings screen, seeded with the server's current
    /// verification level.
    fn open_settings(&mut self) {
        self.view = MainView::Settings;
        self.welcome_editor = None;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadWelcome {
                server_id: server.id,
            });
            self.settings_level = server.verification_level;
            self.settings_duration = if server.verification_duration_secs > 0 {
                server.verification_duration_secs.to_string()
            } else {
                String::new()
            };
        }
        self.audit_entries.clear();
        self.audit_has_more = false;
        if self.can_view_audit_log() {
            self.load_audit_log(None);
        }
    }

    /// Close the welcome screen for good.
    fn dismiss_welcome(&mut self) {
        if let Some(screen) = self.welcome.as_mut() {
            screen.show = false;
            self.net.send(Command::DismissWelcome {
                server_id: screen.server_id,
            });
        }
    }

    /// Open the scheduled-events screen.
    fn open_events(&mut self) {
        self.view = MainView::Events;
        self.event_editor = None;
        self.confirm_delete_event = None;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadEvents {
                server_id: server.id,
            });
        }
    }

    /// Open the onboarding screen.
    fn open_onboarding(&mut self) {
        self.view = MainView::Onboarding;
        self.onboarding_editor = None;
        self.confirm_delete_question = None;
        if let Some(server) = &self.current_server {
            self.net.send(Command::LoadOnboarding {
                server_id: server.id,
            });
        }
    }

    /// Open the message-search screen.
    fn open_search(&mut self) {
        self.view = MainView::Search;
    }

    /// Open the Activities screen for the current channel (ticket #17). It
    /// shows the catalogue of Activities and those already running here.
    fn open_activities(&mut self) {
        self.view = MainView::Activities;
        // Refresh the catalogue and the running list for this channel.
        self.net.send(Command::ListActivities);
        if let Some(channel) = &self.current_channel {
            self.net.send(Command::ListChannelActivities {
                channel_id: channel.id,
            });
        }
    }

    fn back_to_chat(&mut self) {
        self.view = MainView::Chat;
        self.role_editor = None;
        self.confirm_delete_role = None;
        self.event_editor = None;
        self.confirm_delete_event = None;
        self.onboarding_editor = None;
        self.confirm_delete_question = None;
        self.channel_overrides_editor = None;
    }

    /// Load the channel's commands once "/" is typed; forget them otherwise,
    /// so the next "/" sees an up to date list.
    fn sync_slash_commands(&mut self) {
        let ids = self
            .current_server
            .as_ref()
            .zip(self.current_channel.as_ref())
            .map(|(s, c)| (s.id, c.id));
        match ids {
            Some((server_id, channel_id)) if self.input.starts_with('/') => {
                if self.slash_commands.as_ref().map(|c| c.0) != Some(channel_id) {
                    self.slash_commands = Some((channel_id, None));
                    self.net.send(Command::LoadCommands {
                        server_id,
                        channel_id,
                    });
                }
            }
            _ => self.slash_commands = None,
        }
    }

    /// What to show above the composer while "/…" is being typed: the matching
    /// commands while the name is being written, then the one being filled in.
    fn slash_suggestions(&self) -> Vec<SlashCommand> {
        let Some(text) = self.input.strip_prefix('/') else {
            return Vec::new();
        };
        let Some((_, Some(Ok(commands)))) = &self.slash_commands else {
            return Vec::new();
        };
        let named = text.contains(char::is_whitespace);
        let typed = text.split_whitespace().next().unwrap_or("");
        let mut matching: Vec<SlashCommand> = commands
            .iter()
            .filter(|c| {
                if named {
                    c.command.name == typed
                } else {
                    c.command.name.starts_with(typed)
                }
            })
            .cloned()
            .collect();
        if named {
            matching.sort_by_key(|c| Some(c.bot_id) != self.picked_bot);
            matching.truncate(1);
        }
        matching
    }

    fn pick_command(&mut self, command: &SlashCommand) {
        self.input = format!("/{} ", command.command.name);
        self.picked_bot = Some(command.bot_id);
        self.refocus_input = true;
    }

    /// Handle the composer's text as a slash command. Returns `false` when it
    /// is an ordinary message.
    fn run_slash_command(&mut self) -> bool {
        let input = self.input.trim().to_string();
        let Some((name, rest)) = slash::split(&input) else {
            return false;
        };
        let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) else {
            return false;
        };
        let (server_id, channel_id) = (server.id, channel.id);
        let commands = match &self.slash_commands {
            Some((_, Some(Ok(commands)))) => commands,
            Some((_, Some(Err(error)))) => {
                let error = format!("/{name}: {error}");
                self.toasts.add(Toast::new(error));
                return true;
            }
            // Still loading: keep the text for another try.
            _ => return true,
        };
        // A channel without commands treats "/…" as any other text.
        if commands.is_empty() {
            return false;
        }
        let found = commands
            .iter()
            .filter(|c| c.command.name == name)
            .min_by_key(|c| Some(c.bot_id) != self.picked_bot)
            .cloned();
        let Some(found) = found else {
            // Half a name: complete it to the first match.
            match self.slash_suggestions().first().cloned() {
                Some(first) if rest.is_empty() => self.pick_command(&first),
                _ => self
                    .toasts
                    .add(Toast::new(format!("There is no command /{name} here."))),
            }
            return true;
        };
        match slash::parse_options(&found.command, rest) {
            Ok(options) => {
                self.running_commands.push(found.command.name.clone());
                self.net.send(Command::Invoke {
                    server_id,
                    channel_id,
                    request: InvokeCommandRequest {
                        bot_id: found.bot_id,
                        name: found.command.name,
                        options,
                    },
                });
                self.input.clear();
            }
            Err(error) => {
                self.toasts.add(Toast::new(error));
                if rest.is_empty() {
                    self.pick_command(&found);
                }
            }
        }
        true
    }

    /// The command list and the commands still running, floating above the
    /// composer. Floating keeps the field's widget id, and so its focus, the
    /// same whether or not there is anything to show.
    fn ui_slash_popup(&mut self, ctx: &egui::Context, field: egui::Rect) {
        let typing = self.input.starts_with('/');
        if !typing && self.running_commands.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("slash_popup"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::LEFT_BOTTOM)
            .fixed_pos(field.left_top() - egui::vec2(0.0, 12.0))
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(field.width());
                    for name in &self.running_commands {
                        ui.label(
                            RichText::new(format!("Waiting for the bot to answer /{name}…"))
                                .small()
                                .weak(),
                        );
                    }
                    if typing {
                        glass::panel(ui, |ui| self.ui_slash_suggestions(ui));
                    }
                });
            });
    }

    /// The command list, or a line saying why there is none.
    fn ui_slash_suggestions(&mut self, ui: &mut Ui) {
        match &self.slash_commands {
            Some((_, Some(Err(error)))) => {
                ui.label(
                    RichText::new(format!("You cannot run commands here: {error}"))
                        .small()
                        .weak(),
                );
            }
            Some((_, Some(Ok(commands)))) if commands.is_empty() => {
                ui.label(RichText::new("No commands in this channel.").small().weak());
            }
            _ => {
                let mut picked = None;
                scroll_area(ui.ctx())
                    .id_salt("slash_commands")
                    .max_height(SLASH_LIST_HEIGHT)
                    .show(ui, |ui| {
                        for command in self.slash_suggestions() {
                            let row = ListRow::new(slash::usage(&command.command)).subtitle(
                                format!("{}  ({})", command.command.description, command.bot_name),
                            );
                            if ui.add(row).clicked() {
                                picked = Some(command);
                            }
                        }
                    });
                if let Some(command) = picked {
                    self.pick_command(&command);
                }
            }
        }
    }

    fn send_message(&mut self) {
        // A timed-out member cannot send; the server would refuse anyway, and
        // the typed text is kept so nothing is lost.
        if self.my_timeout_until().is_some() {
            return;
        }
        if self.run_slash_command() {
            return;
        }
        let content = self.input.trim().to_string();
        // A message may be text, files, or both; it is only empty when there
        // is neither.
        if content.is_empty() && self.pending_attachments.is_empty() {
            return;
        }
        if let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) {
            let attachment_ids: Vec<Uuid> = self.pending_attachments.iter().map(|a| a.id).collect();
            self.net.send(Command::SendMessage {
                server_id: server.id,
                channel_id: channel.id,
                content,
                reply_to: self.replying_to.as_ref().map(|r| r.id),
                attachment_ids,
            });
            self.input.clear();
            self.replying_to = None;
            self.pending_attachments.clear();
        }
    }

    /// Send the composer's text in the open conversation (ticket #47). The
    /// message comes back over the WebSocket like every other message.
    fn send_dm_message(&mut self) {
        let content = self.dm_input.trim().to_string();
        if content.is_empty() {
            return;
        }
        if let Some(conversation) = &self.open_conversation {
            self.net.send(Command::SendDmMessage {
                conversation_id: conversation.id,
                content,
            });
            self.dm_input.clear();
        }
    }

    /// Open the native file picker and upload the chosen file(s) to the
    /// current channel. Each upload becomes a pending attachment that rides
    /// along with the next sent message.
    fn attach_files(&mut self) {
        let Some((server_id, channel_id)) = self
            .current_server
            .as_ref()
            .map(|s| s.id)
            .zip(self.current_channel.as_ref().map(|c| c.id))
        else {
            return;
        };
        let paths = rfd::FileDialog::new()
            .set_title("Attach files")
            .pick_files();
        let Some(paths) = paths else { return };
        for path in paths {
            self.net.send(Command::UploadAttachment {
                server_id,
                channel_id,
                path,
            });
        }
    }

    /// Remove a pending attachment from the composer without sending it.
    fn remove_pending_attachment(&mut self, id: Uuid) {
        self.pending_attachments.retain(|a| a.id != id);
    }

    fn submit_auth(&mut self) {
        if self.busy {
            return;
        }
        let server_url = self.server_url.trim().to_string();
        if server_url.is_empty() {
            self.auth_error = Some("Enter a server address.".into());
            return;
        }
        let email = self.email.trim().to_string();
        let password = self.password.clone();
        if email.is_empty() || password.is_empty() {
            self.auth_error = Some("Enter your email and password.".into());
            return;
        }
        if self.auth_mode == AuthMode::Register && password.len() < 8 {
            self.auth_error = Some("Password must be at least 8 characters.".into());
            return;
        }
        self.busy = true;
        self.auth_error = None;
        match self.auth_mode {
            AuthMode::SignIn => self.net.send(Command::Login {
                server_url,
                email,
                password,
            }),
            AuthMode::Register => {
                let username = if self.username.trim().is_empty() {
                    None
                } else {
                    Some(self.username.trim().to_string())
                };
                self.net.send(Command::Register {
                    server_url,
                    email,
                    password,
                    username,
                });
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.drain_activity_window();
        self.handle_ptt_input(ui.ctx());
        self.ui_screen_share_windows(ui.ctx());

        // While an Activity window is open, keep polling its event channel so
        // messages the web app sends are relayed promptly. The window thread
        // wakes on its own ~30 ms cadence; match it here.
        if self.activity_window.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(30));
        }

        // When a timeout expires while the app sits idle, repaint at that
        // moment so the notices and the member list marker clear without any
        // input. A `timeout_until` in the past already counts as no timeout.
        let now = now_ms();
        if let Some(until) = self
            .members
            .iter()
            .filter_map(|m| m.timeout_until)
            .filter(|t| *t > now)
            .min()
        {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis((until - now) as u64));
        }

        match self.screen {
            Screen::Auth => self.ui_auth(ui),
            Screen::Main => self.ui_main(ui),
        }
    }
}

// ---------------------------------------------------------------------------
// auth screen
// ---------------------------------------------------------------------------

impl App {
    fn ui_auth(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical(|ui| {
                ui.add_space(60.0);
                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                    ui.set_width(380.0);
                    Card::new().show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(8.0);
                            ui.label(RichText::new("Carbonis").heading().size(28.0).color(BRAND));
                            ui.label(
                                RichText::new("Chat for your community's games")
                                    .small()
                                    .weak(),
                            );
                            ui.add_space(12.0);
                        });

                        // Sign in / Register toggle
                        ui.horizontal(|ui| {
                            let sign_in = if self.auth_mode == AuthMode::SignIn {
                                Button::filled("Sign in")
                            } else {
                                Button::text("Sign in")
                            };
                            if ui.add(sign_in).clicked() {
                                self.auth_mode = AuthMode::SignIn;
                                self.auth_error = None;
                            }
                            let create = if self.auth_mode == AuthMode::Register {
                                Button::filled("Create account")
                            } else {
                                Button::text("Create account")
                            };
                            if ui.add(create).clicked() {
                                self.auth_mode = AuthMode::Register;
                                self.auth_error = None;
                            }
                        });
                        ui.add_space(8.0);

                        ui.add(
                            TextField::new(&mut self.server_url, "Server address")
                                .hint("http://localhost:8080"),
                        );
                        ui.add(TextField::new(&mut self.email, "Email").hint("you@example.com"));
                        if self.auth_mode == AuthMode::Register {
                            ui.add(
                                TextField::new(&mut self.username, "Username")
                                    .hint("optional, defaults to your email"),
                            );
                        }
                        let pw_response =
                            ui.add(TextField::new(&mut self.password, "Password").password());
                        if self.auth_mode == AuthMode::Register {
                            ui.label(RichText::new("At least 8 characters.").small().weak());
                        }

                        if let Some(err) = &self.auth_error {
                            ui.colored_label(Color32::from_rgb(0xF2, 0xB8, 0xB5), err);
                        }

                        ui.add_space(8.0);
                        let label = if self.auth_mode == AuthMode::SignIn {
                            "Sign in"
                        } else {
                            "Create account"
                        };
                        let button =
                            Button::filled(if self.busy { "Please wait…" } else { label })
                                .full_width();
                        if self.busy {
                            ui.add_enabled(false, button);
                        } else if ui.add(button).clicked()
                            || (pw_response.has_focus()
                                && ui.ctx().input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            self.submit_auth();
                        }
                        ui.add_space(8.0);
                    });
                });
            });
        });
    }
}

// ---------------------------------------------------------------------------
// main screen
// ---------------------------------------------------------------------------

impl App {
    fn ui_main(&mut self, ui: &mut egui::Ui) {
        glass::paint_backdrop(ui);
        // Panels are added outermost-first; the central panel goes last.
        // Server rail (leftmost)
        egui::Panel::left("rail")
            .exact_size(64.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(8, 8)))
            .show(ui, |ui| {
                glass::panel(ui, |ui| self.ui_rail(ui));
            });

        // Channel list (inside the rail)
        egui::Panel::left("channels")
            .exact_size(220.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(glass::panel_frame())
            .show(ui, |ui| {
                glass::paint_panel(ui);
                glass::panel(ui, |ui| self.ui_channels(ui));
            });

        // Member list (right edge)
        egui::Panel::right("members")
            .exact_size(216.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(glass::panel_frame())
            .show(ui, |ui| {
                glass::paint_panel(ui);
                glass::panel(ui, |ui| self.ui_members(ui));
            });

        // Message view (fills the rest, shown last)
        egui::CentralPanel::default()
            .frame(glass::panel_frame())
            .show(ui, |ui| {
                glass::paint_panel(ui);
                // An open conversation replaces the channel view (ticket #47).
                if self.open_conversation.is_some() {
                    self.ui_conversation(ui);
                } else {
                    match self.view {
                        MainView::Chat => self.ui_messages(ui),
                        MainView::Roles => self.ui_roles(ui),
                        MainView::Events => self.ui_events(ui),
                        MainView::Onboarding => self.ui_onboarding(ui),
                        MainView::Search => self.ui_search(ui),
                        MainView::Settings => self.ui_server_settings(ui),
                        MainView::ChannelOverrides => self.ui_channel_overrides(ui),
                        MainView::Activities => self.ui_activities(ui),
                    }
                }
                self.ui_dialogs(ui);
            });
    }

    fn ui_rail(&mut self, ui: &mut Ui) {
        // The add/join button is pinned to the bottom of the rail. Adding it
        // as a bottom panel reserves its space up front; a spacer that
        // consumed all the remaining height would push it off the edge and
        // clip it away.
        egui::Panel::bottom("rail_add")
            .exact_size(56.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    let add = IconButton::new(icon::ADD, "Add or join a server");
                    if glass::rail(ui, |ui| ui.add(add)).clicked() {
                        self.show_add = true;
                    }
                });
            });

        ui.vertical(|ui| {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                let servers = self.servers.clone();
                let current = self.current_server.as_ref().map(|s| s.id);
                for server in &servers {
                    if server_circle(ui, server, Some(server.id) == current) {
                        self.net.send(Command::OpenServer {
                            server_id: server.id,
                        });
                    }
                }
            });
        });
    }

    fn ui_channels(&mut self, ui: &mut Ui) {
        // The user panel is pinned to the bottom of the sidebar. Adding it as
        // a bottom panel reserves its space up front; a spacer that consumed
        // all the remaining height would push the panel (and the Sign out
        // button) off the edge and clip it away.
        egui::Panel::bottom("user_panel")
            .exact_size(52.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.separator();
                self.ui_user_panel(ui);
            });

        // The rest scrolls: with a voice panel open, the channels and buttons
        // can be taller than the window.
        scroll_area(ui.ctx())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;

                // The open server: its name and connection state, in a card at
                // the top of the sidebar.
                if let Some(server) = &self.current_server {
                    Card::new().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(glass::name(&server.name, 16.0));
                        ui.label(
                            RichText::new(if self.ws_connected {
                                "connected"
                            } else {
                                "connecting…"
                            })
                            .small()
                            .color(if self.ws_connected {
                                colors.on_surface_muted
                            } else {
                                GLASS_COLORS.error
                            }),
                        );
                    });
                    ui.add_space(10.0);
                }

                // Direct messages (ticket #48). Shown whatever server is open,
                // or none at all.
                ui.horizontal(|ui| sidebar_header(ui, "DIRECT MESSAGES"));
                let conversations = self.conversations.clone();
                let open_id = self.open_conversation.as_ref().map(|c| c.id);
                for conversation in &conversations {
                    let title = match (&conversation.recipient, &conversation.name) {
                        (Some(user), _) => user.username.clone(),
                        (None, Some(name)) => name.clone(),
                        (None, None) => "Group".to_string(),
                    };
                    if dm_row(ui, &title, Some(conversation.id) == open_id) {
                        self.open_conversation = Some(conversation.clone());
                        self.dm_messages.clear();
                        self.dm_input = String::new();
                        self.net.send(Command::OpenConversation {
                            conversation_id: conversation.id,
                        });
                    }
                }
                if conversations.is_empty() {
                    ui.label(RichText::new("No direct messages yet.").small().weak());
                }
                ui.separator();

                // Channels header with a create button (shown only to members
                // with Create Channel; the server refuses the request otherwise).
                let can_create_channel = self.my_permissions().implies(Permissions::CREATE_CHANNEL);
                ui.horizontal(|ui| {
                    sidebar_header(ui, "TEXT CHANNELS");
                    if can_create_channel
                        && ui
                            .add(IconButton::new(icon::ADD, "Create channel"))
                            .clicked()
                    {
                        self.show_create_channel = true;
                    }
                });

                let channels = self.channels.clone();
                let current = self.current_channel.as_ref().map(|c| c.id);
                for channel in channels
                    .iter()
                    .filter(|c| c.kind != ChannelKind::Voice && c.kind != ChannelKind::Stage)
                {
                    let selected = Some(channel.id) == current;
                    if channel_row(ui, channel, selected) {
                        self.select_channel(channel.clone());
                    }
                }

                if self.channels.is_empty() && self.current_server.is_some() {
                    ui.label(RichText::new("No channels yet.").small().weak());
                }

                // Voice channels: one click joins, and the panel below shows who
                // is connected and speaking.
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    sidebar_header(ui, "VOICE CHANNELS");
                    if can_create_channel
                        && ui
                            .add(IconButton::new(icon::ADD, "Create channel"))
                            .clicked()
                    {
                        self.show_create_channel = true;
                    }
                });
                let voice_channels: Vec<Channel> = channels
                    .iter()
                    .filter(|c| c.kind == ChannelKind::Voice)
                    .cloned()
                    .collect();
                let voice_channel_id = self.voice.state().channel_id;
                for channel in &voice_channels {
                    if channel_row(ui, channel, Some(channel.id) == voice_channel_id) {
                        // Already in this channel: clicking again does nothing.
                        if Some(channel.id) != voice_channel_id {
                            self.join_voice(channel);
                        }
                    }
                }
                if voice_channels.is_empty() && self.current_server.is_some() {
                    ui.label(RichText::new("No voice channels yet.").small().weak());
                }

                // The connected voice channel: participants, mute and deafen.
                glass::mini(ui, |ui| self.ui_voice_panel(ui));

                // Stage channels (ticket #11): a larger-talk format where only
                // invited speakers talk. Clicking one opens the stage panel.
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    sidebar_header(ui, "STAGE CHANNELS");
                    if can_create_channel
                        && ui
                            .add(IconButton::new(icon::ADD, "Create channel"))
                            .clicked()
                    {
                        self.show_create_channel = true;
                    }
                });
                let stage_channels: Vec<Channel> = channels
                    .iter()
                    .filter(|c| c.kind == ChannelKind::Stage)
                    .cloned()
                    .collect();
                let current_stage = self.current_channel.as_ref().map(|c| c.id);
                for channel in &stage_channels {
                    let selected = Some(channel.id) == current_stage;
                    if channel_row(ui, channel, selected) {
                        self.select_channel(channel.clone());
                        // Load the live stage state so the panel is populated.
                        if let Some(server) = &self.current_server {
                            self.net.send(Command::LoadStage {
                                server_id: server.id,
                                channel_id: channel.id,
                            });
                        }
                    }
                }
                if stage_channels.is_empty() && self.current_server.is_some() {
                    ui.label(RichText::new("No stage channels yet.").small().weak());
                }

                // The open stage channel: speakers, audience, raised hands and
                // the moderator controls.
                glass::mini(ui, |ui| self.ui_stage_panel(ui));

                // Message search. Every member may search the messages they can
                // see; the server filters results by permission.
                if self.current_server.is_some() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Search;
                    if ui.add(Button::tonal("Search").full_width()).clicked() {
                        self.open_search();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }

                // Scheduled events. Every member may see them; creating one needs
                // MANAGE_EVENTS, which the screen itself gates.
                if self.current_server.is_some() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Events;
                    if ui.add(Button::tonal("Events").full_width()).clicked() {
                        self.open_events();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }

                // Activities (embedded games and apps) for the current channel.
                // Every member may see and join them; the server checks that the
                // caller may view the channel before adding them as a
                // participant (NFR-2).
                if self.current_channel.is_some() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Activities;
                    if ui.add(Button::tonal("Activities").full_width()).clicked() {
                        self.open_activities();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }

                // Member onboarding. Every member may answer the questions; the
                // screen itself gates the owner-only management controls.
                if self.current_server.is_some() {
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Onboarding;
                    if ui.add(Button::tonal("Onboarding").full_width()).clicked() {
                        self.open_onboarding();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }

                // Server settings. Only shown when the caller holds MANAGE_ROLES,
                // so the screen never offers an action the server would refuse.
                if self.current_server.is_some() && self.can_manage_roles() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Roles;
                    if ui
                        .add(Button::tonal("Roles & Permissions").full_width())
                        .clicked()
                    {
                        self.open_roles();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }

                // Server settings (verification level and audit log). Only shown
                // when the caller may use one of them, so the screen never offers
                // something the server would refuse.
                if self.current_server.is_some()
                    && (self.can_manage_server() || self.can_view_audit_log())
                {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    let selected = self.view == MainView::Settings;
                    if ui
                        .add(Button::tonal("Server Settings").full_width())
                        .clicked()
                    {
                        self.open_settings();
                    }
                    if selected {
                        ui.label(RichText::new("open").small().weak());
                    }
                }
            });
    }

    fn ui_user_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(user) = &self.user {
                glass::avatar(ui, &user.username, &initials(&user.username), 34.0, true);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(glass::name(&user.username, 14.0));
                    ui.label(
                        RichText::new(if self.ws_connected {
                            "Online"
                        } else {
                            "Connecting…"
                        })
                        .small()
                        .weak(),
                    );
                });
            }
            // Push the buttons to the right edge.
            ui.add_space(
                (ui.available_width() - 2.0 * 32.0 - ui.spacing().item_spacing.x).max(0.0),
            );
            // Voice settings (ticket #26): push-to-talk mode and its key.
            if ui
                .add(IconButton::new(icon::SETTINGS, "Voice settings"))
                .on_hover_text("Voice settings")
                .clicked()
            {
                self.voice_settings_open = true;
            }
            if ui.add(IconButton::new(icon::LOGOUT, "Sign out")).clicked() {
                self.net.send(Command::Logout);
            }
        });
    }

    fn ui_members(&mut self, ui: &mut Ui) {
        ui.add_space(10.0);
        ui.label(
            RichText::new(format!("MEMBERS — {}", self.members.len()))
                .small()
                .weak(),
        );
        ui.add_space(6.0);

        // Members are grouped by their highest role, highest first, so the
        // hierarchy is visible at a glance. Members with no role come last.
        let members = self.members.clone();
        let mut ranked: Vec<(i64, Member)> = members
            .iter()
            .map(|m| {
                let highest = self
                    .roles
                    .iter()
                    .filter(|r| m.role_ids.contains(&r.id))
                    .map(|r| r.position)
                    .max()
                    .unwrap_or(i64::MIN);
                (highest, m.clone())
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.username.cmp(&b.1.username)));

        let me = self.user.as_ref().map(|u| u.id);
        // Which member's moderation action was clicked, if any. Collected here
        // and applied after the loop, because the row closures borrow `self`.
        let mut action: Option<(Uuid, bool)> = None;
        // Which member was chosen for a direct message (ticket #47).
        let mut dm_target: Option<Uuid> = None;
        for (_position, member) in &ranked {
            let roles = self.role_names_for(member);
            // A timeout that has already ended counts as no timeout.
            let timed_out = member.timeout_until.and_then(active_timeout).is_some();
            let can_timeout = self.can_timeout(member);
            ui.horizontal_top(|ui| {
                let own = Some(member.user_id) == me;
                glass::avatar(ui, &member.username, &initials(&member.username), 30.0, own);
                // The text leaves room for the buttons, so a long name is
                // shortened instead of pushing them out of the panel.
                let buttons = if own { 6.0 } else { 36.0 } + if can_timeout { 50.0 } else { 0.0 };
                let text_width = (ui.available_width() - buttons).max(60.0);
                ui.vertical(|ui| {
                    ui.set_width(text_width);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.horizontal(|ui| {
                        let label = if Some(member.user_id) == me {
                            format!("{} (you)", member.username)
                        } else {
                            member.username.clone()
                        };
                        // A long name leaves room for the bot mark after it.
                        let mark = if member.is_bot { 34.0 } else { 0.0 };
                        ui.scope(|ui| {
                            ui.set_max_width(text_width - mark);
                            ui.add(egui::Label::new(glass::name(label, 14.0)).truncate());
                        });
                        // Bots are marked so members can tell them apart at a
                        // glance.
                        if member.is_bot {
                            ui.label(RichText::new("BOT").small().color(
                                carbonis_ui::current_theme(ui.ctx()).tokens().colors.primary,
                            ));
                        }
                    });
                    // A timed-out member is marked, and told until when the
                    // mute lifts. The server enforces it; this only tells the
                    // member (and moderators) what is going on. Timeouts can
                    // last up to 28 days, so the date is shown when the end
                    // is not today.
                    if let Some(until) = member.timeout_until.and_then(active_timeout) {
                        let when = if same_local_day(until, now_ms()) {
                            format_time(until)
                        } else {
                            format_local_time(until)
                        };
                        ui.label(
                            RichText::new(format!("TIMED OUT until {when}"))
                                .small()
                                .color(GLASS_COLORS.error),
                        );
                    }
                    if roles.is_empty() {
                        ui.label(RichText::new("no roles").small().weak());
                    } else {
                        // One line per role, highest first.
                        for role in &roles {
                            ui.label(
                                RichText::new(role).small().color(
                                    carbonis_ui::current_theme(ui.ctx())
                                        .tokens()
                                        .colors
                                        .on_surface_muted,
                                ),
                            );
                        }
                    }
                });
                glass::mini(ui, |ui| {
                    // Everyone else can be messaged directly (ticket #47).
                    if Some(member.user_id) != me
                        && ui
                            .add(IconButton::new(icon::MAIL, "Message"))
                            .on_hover_text(format!("Message @{}", member.username))
                            .clicked()
                    {
                        dm_target = Some(member.user_id);
                    }
                    // Moderators get one affordance per member they may act on:
                    // start a timeout, or end the running one early.
                    if can_timeout {
                        let label = if timed_out { "End" } else { "Mute" };
                        if ui
                            .add(Button::text(label).destructive())
                            .on_hover_text(if timed_out {
                                "End this member's timeout early"
                            } else {
                                "Time this member out"
                            })
                            .clicked()
                        {
                            action = Some((member.user_id, timed_out));
                        }
                    }
                });
            });
            ui.add_space(6.0);
        }

        // Apply the moderation action chosen above.
        if let Some((user_id, timed_out)) = action {
            self.moderation_reason.clear();
            if timed_out {
                self.end_timeout_target = Some(user_id);
            } else {
                self.timeout_target = Some(user_id);
                self.timeout_duration_secs = DEFAULT_TIMEOUT_SECS;
                self.timeout_minutes_text = (DEFAULT_TIMEOUT_SECS / 60).to_string();
            }
        }
        // Open a direct message with the chosen member (ticket #47).
        if let Some(user_id) = dm_target {
            self.net.send(Command::StartDm { user_id });
        }
    }

    fn ui_messages(&mut self, ui: &mut Ui) {
        // Header
        let mut open_follows = false;
        glass::panel(ui, |ui| {
            ui.horizontal(|ui| {
                // As high as the buttons, so the name is level with them.
                ui.set_min_height(34.0);
                ui.add_space(8.0);
                // Cloned so the channel-settings button can call `&mut self`
                // methods while the header is being drawn.
                if let Some(channel) = self.current_channel.clone() {
                    ui.label(glass::name(
                        format!("{} {}", channel_marker(channel.kind), channel.name),
                        18.0,
                    ));
                    ui.add_space(8.0);
                    if ui
                        .add(IconButton::new(icon::SHARE, "Create an invite"))
                        .clicked()
                    {
                        if let Some(server) = &self.current_server {
                            self.net.send(Command::CreateInvite {
                                server_id: server.id,
                            });
                        }
                    }
                    // Channel settings: per-channel role overrides (ticket #43).
                    // Only shown to users who may manage roles.
                    if self.can_manage_roles()
                        && ui
                            .add(IconButton::new(icon::SETTINGS, "Channel settings"))
                            .clicked()
                    {
                        self.open_channel_overrides(channel.id);
                    }
                    // Threads started from this channel's messages (ticket #20).
                    // Voice channels have no message timeline to thread from.
                    let is_voice = channel.kind == ChannelKind::Voice;
                    if !is_voice
                        && ui
                            .add(Button::tonal(if self.show_threads {
                                "Hide threads"
                            } else {
                                "Threads"
                            }))
                            .on_hover_text("Threads started from a message")
                            .clicked()
                    {
                        self.show_threads = !self.show_threads;
                        if self.show_threads {
                            self.load_threads();
                        }
                    }
                    // An announcement channel can be followed into other servers'
                    // channels.
                    if channel.kind == ChannelKind::Announcement
                        && ui
                            .add(Button::tonal("Follow"))
                            .on_hover_text("Copy new announcements into a channel of your server")
                            .clicked()
                    {
                        open_follows = true;
                    }
                } else {
                    ui.label(RichText::new("Carbonis").heading().size(18.0));
                }
            });
        });
        if open_follows {
            self.open_follows();
        }
        // Say who may post here, so a member who cannot post knows why.
        if let Some(channel) = &self.current_channel {
            if channel.kind == ChannelKind::Announcement
                && !self
                    .my_permissions()
                    .implies(Permissions::POST_ANNOUNCEMENTS)
            {
                ui.label(
                    RichText::new("Only roles with Post Announcements can post here.")
                        .small()
                        .weak(),
                );
            }
        }
        // Say the server's verification level, so a member who does not meet
        // it knows why before they try to post. The server enforces it; this
        // only tells the member what is going on.
        if let Some(server) = &self.current_server {
            if let Some(reason) = self.verification_block_reason(server) {
                ui.label(RichText::new(reason).small().weak());
            }
        }
        ui.separator();

        if self.current_channel.is_none() {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                if self.servers.is_empty() {
                    ui.label(RichText::new("Welcome to Carbonis!").heading());
                    ui.label("Create a server or join one with an invite code.");
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.add(Button::filled("Create a server")).clicked() {
                            self.show_create_server = true;
                        }
                        if ui.add(Button::tonal("Join a server")).clicked() {
                            self.show_join = true;
                        }
                    });
                } else {
                    ui.label("Select a channel to start chatting.");
                }
            });
            return;
        }

        if self
            .current_channel
            .as_ref()
            .is_some_and(|c| c.kind == ChannelKind::Forum)
        {
            self.ui_forum(ui);
            return;
        }

        // A thread replaces the channel view while it is open, and the
        // channel's thread list replaces it while it is shown (ticket #20).
        if self.open_thread.is_some() {
            self.ui_thread(ui);
            return;
        }
        if self.show_threads {
            self.ui_thread_list(ui);
            return;
        }

        // The input bar is pinned to the bottom of the message area. Adding it
        // as a bottom panel reserves that space up front; the message list
        // below fills whatever is left. (A plain `allocate_ui` would shrink to
        // the content, which collapses while the channel is empty.)
        // While composing a reply, a bar above the field shows what is being
        // replied to and offers a way to cancel. Files waiting to be sent get
        // their own row above the field.
        let replying = self.replying_to.is_some();
        let has_pending = !self.pending_attachments.is_empty();
        // A timed-out member is told when the mute lifts and cannot send;
        // anything already typed is kept.
        let timed_out_until = self.my_timeout_until();
        self.sync_slash_commands();
        let panel_height = (if replying { 92.0 } else { 62.0 })
            + if has_pending { 40.0 } else { 0.0 }
            + if timed_out_until.is_some() { 22.0 } else { 0.0 };
        egui::Panel::bottom("message_input")
            .exact_size(panel_height)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                glass::panel(ui, |ui| {
                    ui.add_space(6.0);
                    if let Some(until) = timed_out_until {
                        ui.label(
                            RichText::new(format!(
                                "You are timed out until {}",
                                format_local_time(until)
                            ))
                            .small()
                            .color(GLASS_COLORS.error),
                        );
                    }
                    if let Some(reply) = self.replying_to.clone() {
                        let who = reply
                            .author_name
                            .as_deref()
                            .map(|name| format!("@{name}"))
                            .unwrap_or_else(|| "the original message".to_string());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Replying to {who}"))
                                    .small()
                                    .color(BRAND),
                            );
                            if glass::mini(ui, |ui| ui.add(Button::text("Cancel"))).clicked() {
                                self.replying_to = None;
                            }
                        });
                    }
                    // Files uploaded but not yet sent, shown as chips with a remove
                    // button; images get a small thumbnail.
                    if has_pending {
                        let pending = self.pending_attachments.clone();
                        ui.horizontal(|ui| {
                            for attachment in &pending {
                                self.ui_pending_attachment(ui, attachment);
                            }
                        });
                    }
                    // The composer is one rounded box: attach button, the field
                    // filling the middle, and the Send button at the right edge.
                    glass::composer(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.set_min_height(41.0);
                            // The attach button opens the native file picker.
                            if ui
                                .add(IconButton::new(icon::UPLOAD, "Attach a file"))
                                .on_hover_text("Attach a file")
                                .clicked()
                            {
                                self.attach_files();
                            }
                            // The field takes the width that is left after the Send
                            // button, which keeps its width at the right edge.
                            let send_width = 72.0;
                            let field_width =
                                (ui.available_width() - send_width - ui.spacing().item_spacing.x)
                                    .max(80.0);
                            let field = TextField::new(&mut self.input, "").hint(format!(
                                "Message #{}",
                                self.current_channel
                                    .as_ref()
                                    .map(|c| c.name.as_str())
                                    .unwrap_or("")
                            ));
                            let response = ui
                                .scope(|ui| {
                                    ui.set_width(field_width);
                                    ui.add(field)
                                })
                                .inner;
                            let send = ui.add(Button::filled("Send").min_width(send_width));
                            glass::shine(ui, send.rect, 6.0);
                            let send_clicked = send.clicked();
                            if std::mem::take(&mut self.refocus_input) {
                                response.request_focus();
                                let end = egui::text::CCursor::new(self.input.chars().count());
                                if let Some(mut edit) =
                                    egui::text_edit::TextEditState::load(ui.ctx(), response.id)
                                {
                                    edit.cursor
                                        .set_char_range(Some(egui::text::CCursorRange::one(end)));
                                    edit.store(ui.ctx(), response.id);
                                }
                            }
                            // A single-line field gives up focus on Enter, so that is
                            // the frame to look for; take the focus back afterwards.
                            let entered = response.lost_focus() && ctx_input_enter(ui);
                            if entered {
                                response.request_focus();
                            }
                            if entered || send_clicked {
                                self.send_message();
                            }
                            self.ui_slash_popup(ui.ctx(), response.rect);
                        });
                    });
                })
            });

        // Message list fills the space above the input bar.
        glass::panel(ui, |ui| {
            scroll_area(ui.ctx()).stick_to_bottom(true).show(ui, |ui| {
                if self.has_more {
                    if ui.add(Button::text("Load older messages")).clicked() {
                        if let (Some(server), Some(channel), Some(first)) = (
                            &self.current_server,
                            &self.current_channel,
                            self.messages.first(),
                        ) {
                            let _ = server;
                            let _ = channel;
                            self.net.send(Command::LoadOlder {
                                server_id: server.id,
                                channel_id: channel.id,
                                before: first.id,
                            });
                        }
                    }
                    ui.add_space(6.0);
                }
                let messages = self.messages.clone();
                let me = self.user.as_ref().map(|u| u.id);
                for message in &messages {
                    self.ui_message(ui, message, me, false);
                }
                // A search jump: scroll to the target message once it is rendered,
                // then stop so the user can scroll away freely.
                if self.scroll_pending {
                    if let Some(target) = self.scroll_to_message {
                        if let Some(rect) = self.message_rects.get(&target).copied() {
                            ui.scroll_to_rect(rect, Some(Align::Center));
                        }
                    }
                    self.scroll_pending = false;
                }
            })
        });
    }

    /// The conversation view: a direct message with the recipient's name,
    /// the history and a composer (ticket #47). Shown in place of the
    /// channel view while [`Self::open_conversation`] is set.
    fn ui_conversation(&mut self, ui: &mut Ui) {
        let Some(conversation) = self.open_conversation.clone() else {
            return;
        };
        let title = conversation
            .name
            .clone()
            .or_else(|| conversation.recipient.as_ref().map(|u| u.username.clone()))
            .unwrap_or_else(|| "Conversation".to_string());

        // Header: a way back to the channel and who the conversation is with.
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui
                .add(IconButton::new(icon::ARROW_BACK, "Back to the channel"))
                .on_hover_text("Back to the channel")
                .clicked()
            {
                self.close_conversation();
            }
            ui.label(
                RichText::new(format!("Direct message — @{title}"))
                    .heading()
                    .size(18.0),
            );
        });
        ui.separator();

        // The composer is pinned to the bottom of the message area, like the
        // channel view's.
        egui::Panel::bottom("dm_input")
            .exact_size(62.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.add_space(6.0);
                glass::composer(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(41.0);
                        // The Send button is added first so it keeps its width;
                        // the field fills the rest.
                        let send = ui.add(Button::filled("Send").min_width(72.0));
                        glass::shine(ui, send.rect, 6.0);
                        let send_clicked = send.clicked();
                        let field = TextField::new(&mut self.dm_input, "")
                            .hint(format!("Message @{title}"));
                        let response = ui.add(field);
                        // A single-line field gives up focus on Enter, so that is
                        // the frame to look for; take the focus back afterwards.
                        let entered = response.lost_focus() && ctx_input_enter(ui);
                        if entered {
                            response.request_focus();
                        }
                        if entered || send_clicked {
                            self.send_dm_message();
                        }
                    })
                });
            });

        // The history fills the space above the composer.
        scroll_area(ui.ctx()).stick_to_bottom(true).show(ui, |ui| {
            if self.dm_messages.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label("No messages yet. Say hello!");
                });
                return;
            }
            let messages = self.dm_messages.clone();
            for message in &messages {
                ui.horizontal_top(|ui| {
                    let own = self.user.as_ref().map(|u| u.id) == Some(message.sender_id);
                    glass::avatar(
                        ui,
                        &message.sender_name,
                        &initials(&message.sender_name),
                        24.0,
                        own,
                    );
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&message.sender_name).strong());
                            ui.label(
                                RichText::new(format_time(message.created_at))
                                    .small()
                                    .weak(),
                            );
                        });
                        ui.label(&message.content);
                    });
                });
                ui.add_space(6.0);
            }
        });
    }

    /// Leave the open conversation and return to the channel view
    /// (ticket #47).
    fn close_conversation(&mut self) {
        self.open_conversation = None;
        self.dm_messages.clear();
        self.dm_input = String::new();
    }

    /// Render one pending attachment as a chip in the composer: a small image
    /// thumbnail when it is an image, the file name, and a remove button.
    fn ui_pending_attachment(&mut self, ui: &mut Ui, attachment: &Attachment) {
        ui.horizontal(|ui| {
            // Image thumbnail, if we have one decoded.
            if self.is_image(attachment) {
                let ctx = ui.ctx().clone();
                if let Some(texture) = self.attachment_texture(&ctx, attachment.id) {
                    ui.add(egui::Image::from_texture(&texture).max_size(egui::vec2(32.0, 32.0)));
                }
            }
            ui.label(RichText::new(&attachment.filename).small());
            if ui
                .add(IconButton::new(icon::CLOSE, "Remove attachment"))
                .on_hover_text("Remove")
                .clicked()
            {
                self.remove_pending_attachment(attachment.id);
            }
        });
    }

    /// Render the files attached to a message: an inline preview for images and
    /// a download chip (name, size, button) for every file.
    fn ui_attachments(&mut self, ui: &mut Ui, message: &Message) {
        if message.attachments.is_empty() {
            return;
        }
        for attachment in &message.attachments {
            ui.add_space(4.0);
            // Image preview, when it is an image and we have it decoded.
            if self.is_image(attachment) {
                let ctx = ui.ctx().clone();
                if let Some(texture) = self.attachment_texture(&ctx, attachment.id) {
                    ui.add(egui::Image::from_texture(&texture).max_size(egui::vec2(240.0, 180.0)));
                }
            }
            // File name, size and a download button.
            ui.horizontal(|ui| {
                ui.label(RichText::new(&attachment.filename).small());
                ui.label(
                    RichText::new(format!("({})", format_size(attachment.size)))
                        .small()
                        .weak(),
                );
                if glass::mini(ui, |ui| ui.add(Button::tonal("Download"))).clicked() {
                    self.download_attachment(attachment);
                }
            });
        }
    }

    /// Open a native save dialog and download the attachment to the chosen
    /// path. The bytes are fetched by the background task with the caller's
    /// token, so only a member who can view the message can save it.
    fn download_attachment(&mut self, attachment: &Attachment) {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(&attachment.filename)
            .save_file()
        else {
            return;
        };
        self.net.send(Command::DownloadAttachment {
            id: attachment.id,
            filename: attachment.filename.clone(),
            path,
        });
    }

    /// The forum tag manager (ticket #60): add a channel's tags and delete
    /// them. Only offered to holders of Manage Channels; the server enforces it.
    fn ui_tag_manager(&mut self, ui: &mut Ui, channel_id: Uuid) {
        if !self.show_tag_manager {
            return;
        }
        let Some(server_id) = self.current_server.as_ref().map(|s| s.id) else {
            return;
        };
        let mut open = true;
        let mut create = false;
        let mut delete = None;
        let chosen = Dialog::new(&mut open, "Forum tags")
            .message(
                "Members pick these tags when they create a post. \
                 Deleting a tag removes it from every post.",
            )
            .action("Done", ())
            .show_with(ui, |ui| {
                if self.forum_tags.is_empty() {
                    ui.label(RichText::new("No tags yet.").weak());
                }
                for tag in &self.forum_tags {
                    ui.horizontal(|ui| {
                        ui.label(&tag.name);
                        if ui.add(Button::text("Delete")).clicked() {
                            delete = Some(tag.id);
                        }
                    });
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(TextField::new(&mut self.new_tag_name, "New tag").hint("bug"));
                    if ui.add(Button::filled("Add")).clicked() {
                        create = true;
                    }
                });
            });
        self.show_tag_manager = open && chosen.is_none();
        if create {
            let name = self.new_tag_name.trim().to_string();
            if !name.is_empty() {
                self.net.send(Command::CreateTag {
                    server_id,
                    channel_id,
                    name,
                });
            }
        }
        if let Some(tag_id) = delete {
            self.net.send(Command::DeleteTag {
                server_id,
                channel_id,
                tag_id,
            });
        }
    }

    /// A forum channel: the post list with its "New post" form, or one post.
    fn ui_forum(&mut self, ui: &mut Ui) {
        let Some(channel_id) = self.current_channel.as_ref().map(|c| c.id) else {
            return;
        };
        self.ui_tag_manager(ui, channel_id);

        if let Some(post) = self.open_post.clone() {
            let post_id = post.id;
            let opening_id = post.message_id;

            // The reply composer is pinned to the bottom, like the channel and
            // thread views. The server enforces Post Message and the timeout;
            // the client only swaps the box for a note when it would be refused.
            let can_reply = self.my_permissions().implies(Permissions::POST_MESSAGE);
            let timed_out = self.my_timeout_until();
            egui::Panel::bottom("post_reply_input")
                .exact_size(64.0)
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    if !can_reply {
                        ui.label(
                            RichText::new("You do not have permission to reply here.")
                                .small()
                                .weak(),
                        );
                    } else if let Some(until) = timed_out {
                        ui.label(
                            RichText::new(format!(
                                "You are timed out until {}",
                                format_local_time(until)
                            ))
                            .small()
                            .color(Color32::from_rgb(0xF2, 0xB8, 0xB5)),
                        );
                    } else {
                        let mut send = false;
                        ui.horizontal(|ui| {
                            // The Reply button is added first so it keeps its
                            // width; the field fills the rest.
                            let reply_clicked =
                                ui.add(Button::filled("Reply").min_width(72.0)).clicked();
                            let response =
                                ui.add(TextField::new(&mut self.post_reply_draft, "Write a reply"));
                            let entered = response.lost_focus() && ctx_input_enter(ui);
                            send = reply_clicked || entered;
                        });
                        if send {
                            let content = self.post_reply_draft.trim().to_string();
                            if !content.is_empty() {
                                if let Some(server) = &self.current_server {
                                    self.net.send(Command::SendPostReply {
                                        server_id: server.id,
                                        channel_id: post.channel_id,
                                        post_id,
                                        content,
                                    });
                                    self.post_reply_draft.clear();
                                }
                            }
                        }
                    }
                });

            scroll_area(ui.ctx()).stick_to_bottom(true).show(ui, |ui| {
                if ui.add(Button::text("← Back to posts")).clicked() {
                    self.open_post = None;
                    self.post_replies.clear();
                    self.post_reply_draft.clear();
                }
                ui.label(RichText::new(&post.title).heading());
                tag_chips(ui, &post.tags);
                ui.label(RichText::new(post_byline(&post)).small().weak());
                ui.add_space(8.0);
                ui.label(&post.content);
                ui.add_space(8.0);
                ui.separator();
                // The replies, oldest first. The post's own text is the first
                // message of the discussion and is shown above, so it is left
                // out here.
                let me = self.user.as_ref().map(|u| u.id);
                let replies: Vec<Message> = self
                    .post_replies
                    .iter()
                    .filter(|m| m.id != opening_id)
                    .cloned()
                    .collect();
                if replies.is_empty() {
                    ui.label(RichText::new("No replies yet.").weak());
                }
                for message in &replies {
                    self.ui_message(ui, message, me, false);
                }
            });
            return;
        }

        if let Some((title, content)) = &mut self.post_draft {
            ui.add(TextField::new(title, "Title"));
            ui.add_space(4.0);
            ui.add(TextField::new(content, "Text").multiline(4));
            ui.add_space(4.0);
            // The tags to put on the post: a checkbox per tag the channel offers
            // (ticket #60). A tag deleted meanwhile is dropped from the picks.
            if !self.forum_tags.is_empty() {
                ui.label(RichText::new("Tags").small().weak());
                ui.horizontal_wrapped(|ui| {
                    for tag in &self.forum_tags {
                        let mut picked = self.post_draft_tags.contains(&tag.id);
                        if ui.add(Checkbox::new(&mut picked, &tag.name)).clicked() {
                            if picked {
                                self.post_draft_tags.push(tag.id);
                            } else {
                                self.post_draft_tags.retain(|id| *id != tag.id);
                            }
                        }
                    }
                });
                ui.add_space(4.0);
            }
            let tag_ids: Vec<Uuid> = self
                .post_draft_tags
                .iter()
                .copied()
                .filter(|id| self.forum_tags.iter().any(|t| t.id == *id))
                .collect();
            let ready = !self.posting && !title.trim().is_empty() && !content.trim().is_empty();
            let (mut publish, mut cancel) = (false, false);
            ui.horizontal(|ui| {
                publish = ui.add_enabled(ready, Button::filled("Publish")).clicked();
                cancel = ui.add(Button::text("Cancel")).clicked();
            });
            if publish {
                if let Some(server) = &self.current_server {
                    self.net.send(Command::CreatePost {
                        server_id: server.id,
                        channel_id,
                        title: title.clone(),
                        content: content.clone(),
                        tag_ids,
                    });
                    self.posting = true;
                }
            }
            if cancel {
                self.post_draft = None;
            }
            ui.separator();
        } else if ui.add(Button::filled("New post")).clicked() {
            self.post_draft = Some(Default::default());
            self.post_draft_tags.clear();
        }
        // Only holders of Manage Channels (or the owner) see the tag manager.
        if self.my_permissions().implies(Permissions::MANAGE_CHANNELS)
            && ui.add(Button::text("Manage tags")).clicked()
        {
            self.show_tag_manager = true;
        }
        ui.add_space(6.0);

        // The order is applied here, on the posts already loaded, so changing
        // it needs no reload (ticket #59).
        let mut sort = self.post_sort;
        let mut select = Select::new(&mut sort, "Sort posts");
        select = select.option(PostSort::LatestActivity, "Latest activity");
        select = select.option(PostSort::Newest, "Newest");
        ui.horizontal(|ui| {
            ui.set_width(280.0);
            ui.add(select);
        });
        if sort != self.post_sort {
            self.post_sort = sort;
            sort_posts(&mut self.posts, sort);
        }
        // The tag filter (ticket #61) narrows the list shown; it keeps the order
        // the sort picked, and "All tags" clears it.
        if !self.forum_tags.is_empty() {
            ui.add_space(4.0);
            let mut tag_filter = self.post_tag_filter;
            let mut filter = Select::new(&mut tag_filter, "Filter by tag").hint("All tags");
            filter = filter.option(None, "All tags".to_string());
            for tag in &self.forum_tags {
                filter = filter.option(Some(tag.id), tag.name.clone());
            }
            ui.horizontal(|ui| {
                ui.set_width(280.0);
                ui.add(filter);
            });
            self.post_tag_filter = tag_filter;
        }
        ui.add_space(6.0);

        let filter = self.post_tag_filter;
        let shown: Vec<ForumPost> = self
            .posts
            .iter()
            .filter(|p| filter.is_none_or(|id| p.tags.iter().any(|t| t.id == id)))
            .cloned()
            .collect();
        let mut open = None;
        scroll_area(ui.ctx())
            .id_salt(channel_id)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.posts.is_empty() {
                    ui.label(RichText::new("No posts yet.").weak());
                } else if shown.is_empty() {
                    ui.label(RichText::new("No posts with this tag.").weak());
                }
                for post in &shown {
                    let row = egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(&post.title).strong().size(16.0))
                                .selectable(false)
                                .truncate(),
                        );
                        tag_chips(ui, &post.tags);
                        ui.add(
                            egui::Label::new(RichText::new(post_byline(post)).small().weak())
                                .selectable(false),
                        );
                    });
                    if row
                        .response
                        .interact(Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        open = Some(post.clone());
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(post) = open {
            self.show_post(post);
        }
    }

    fn ui_message(&mut self, ui: &mut Ui, message: &Message, me: Option<Uuid>, in_thread: bool) {
        let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
        // Reserved behind the row, so a hovered row can be tinted once its
        // extent is known.
        let hover_slot = ui.painter().add(egui::Shape::Noop);
        let response = ui.horizontal_top(|ui| {
            glass::avatar(
                ui,
                &message.author_name,
                &initials(&message.author_name),
                42.0,
                Some(message.author_id) == me,
            );
            ui.add_space(6.0);
            // The text leaves room for the buttons after it, so they line up
            // at the right edge and long messages wrap before them.
            let buttons = if in_thread { 112.0 } else { 172.0 };
            // In a narrow window they go below the text instead.
            let narrow = ui.available_width() - buttons < 200.0;
            let text_width = ui.available_width() - if narrow { 12.0 } else { buttons };
            ui.vertical(|ui| {
                ui.set_width(text_width);
                ui.spacing_mut().item_spacing.y = 3.0;
                // The message this one replies to, quoted. Clicking the quote
                // scrolls to the parent; when the parent is gone the reply
                // still shows and says so.
                if let Some(reply) = &message.reply_to {
                    let available = reply.author_name.is_some() || reply.excerpt.is_some();
                    let text = match (&reply.author_name, &reply.excerpt) {
                        (Some(author), Some(excerpt)) => format!("↳ @{author}: {excerpt}"),
                        _ => "↳ Original message unavailable".to_string(),
                    };
                    let quote = ui.add(
                        egui::Label::new(
                            RichText::new(text).small().color(colors.on_surface_muted),
                        )
                        .wrap()
                        .sense(Sense::click()),
                    );
                    if quote.clicked() && available {
                        if let Some(rect) = self.message_rects.get(&reply.id).copied() {
                            ui.scroll_to_rect(rect, Some(Align::Center));
                        }
                    }
                }
                ui.horizontal(|ui| {
                    ui.label(glass::name(&message.author_name, 15.0));
                    if message.via_webhook {
                        // Mark messages posted through an incoming webhook so
                        // members can tell them apart from member messages.
                        ui.label(
                            RichText::new("WEBHOOK")
                                .small()
                                .color(colors.on_surface_muted),
                        );
                    }
                    // A copy of an announcement shows where it came from.
                    if let Some(source) = &message.forwarded_from {
                        ui.label(
                            RichText::new(format!(
                                "\u{21B3} forwarded from {} / #{}",
                                source.server_name, source.channel_name
                            ))
                            .small()
                            .color(colors.on_surface_muted),
                        );
                    }
                    ui.label(
                        RichText::new(format_time(message.created_at))
                            .small()
                            .weak(),
                    );
                });
                // Plain text only: user content is never interpreted as markup
                // or script.
                ui.add(egui::Label::new(RichText::new(&message.content)).wrap());

                // Files attached to this message: image previews inline and a
                // download chip for every file.
                self.ui_attachments(ui, message);

                // Emoji reactions: each shows its emoji and count; the viewer's
                // own are highlighted. Clicking one toggles the reaction.
                let server_id = self.current_server.as_ref().map(|s| s.id);
                glass::mini(ui, |ui| {
                    if !message.reactions.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for reaction in &message.reactions {
                                let mine = me
                                    .map(|id| reaction.user_ids.contains(&id))
                                    .unwrap_or(false);
                                let label = format!("{} {}", reaction.emoji, reaction.count);
                                // The chip of a reaction of mine is filled.
                                let btn = ui.add(if mine {
                                    Button::filled(label)
                                } else {
                                    Button::tonal(label)
                                });
                                if btn.clicked() {
                                    if let Some(server_id) = server_id {
                                        self.net.send(Command::ToggleReaction {
                                            server_id,
                                            channel_id: message.channel_id,
                                            message_id: message.id,
                                            emoji: reaction.emoji.clone(),
                                            add: !mine,
                                        });
                                    }
                                }
                            }
                        });
                    }
                    // The emoji picker for this message, when open.
                    if self.emoji_picker_for == Some(message.id) {
                        ui.horizontal_wrapped(|ui| {
                            for &e in EMOJI_PICKER {
                                if ui.add(Button::text(e)).clicked() {
                                    if let Some(server_id) = server_id {
                                        self.net.send(Command::ToggleReaction {
                                            server_id,
                                            channel_id: message.channel_id,
                                            message_id: message.id,
                                            emoji: e.to_string(),
                                            add: true,
                                        });
                                    }
                                    self.emoji_picker_for = None;
                                }
                            }
                            if ui.add(Button::text("\u{2715}")).clicked() {
                                self.emoji_picker_for = None;
                            }
                        });
                    }
                });
                if narrow {
                    ui.horizontal(|ui| self.ui_message_actions(ui, message, in_thread));
                }
            });
            if !narrow {
                self.ui_message_actions(ui, message, in_thread);
            }
        });
        // A message under the pointer is tinted, so the row it belongs to is
        // easy to follow across the reply, reaction and thread buttons.
        if response.response.hovered() {
            ui.painter().set(
                hover_slot,
                egui::epaint::RectShape::new(
                    response.response.rect,
                    6.0,
                    colors.surface,
                    egui::Stroke::NONE,
                    egui::StrokeKind::Inside,
                ),
            );
        }
        // Remember where this message was drawn so a reply quote can jump to it.
        self.message_rects
            .insert(message.id, response.response.rect);
        // Highlight the message a search jump landed on, so the user can find
        // it among the others.
        if self.scroll_to_message == Some(message.id) {
            ui.painter()
                .rect_filled(response.response.rect, 6.0, HIGHLIGHT);
        }
        ui.add_space(8.0);
    }

    /// The buttons of a message: react, reply and start a thread.
    fn ui_message_actions(&mut self, ui: &mut Ui, message: &Message, in_thread: bool) {
        glass::mini(ui, |ui| {
            // Reaction affordance: open the emoji picker for this message.
            if ui.add(Button::text("\u{1f600} +")).clicked() {
                self.emoji_picker_for = Some(message.id);
            }
            // Reply affordance: starts composing a reply to this message.
            if ui.add(Button::text("Reply")).clicked() {
                self.replying_to = Some(ReplyReference {
                    id: message.id,
                    author_name: Some(message.author_name.clone()),
                    excerpt: Some(quote_excerpt(&message.content)),
                });
            }
            // Thread affordance: starts a thread from this message (ticket
            // #20). Only channel messages can be threaded from, so the button
            // is hidden inside a thread view.
            if !in_thread && ui.add(Button::text("Thread")).clicked() {
                self.new_thread = Some((message.id, String::new()));
            }
        });
    }

    /// The channel's thread list (ticket #20): every thread started from a
    /// message in this channel, newest activity first. Clicking one opens it.
    fn ui_thread_list(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if ui.add(Button::text("← Back to messages")).clicked() {
                self.show_threads = false;
            }
            ui.label(RichText::new("Threads").heading().size(16.0));
        });
        ui.separator();

        let mut open = None;
        scroll_area(ui.ctx())
            .id_salt("thread_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.threads.is_empty() {
                    ui.label(
                        RichText::new(
                            "No threads yet. Start one from a message with the Thread button.",
                        )
                        .weak(),
                    );
                }
                for thread in &self.threads {
                    let row = egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(RichText::new(&thread.title).strong().size(16.0))
                                .selectable(false)
                                .truncate(),
                        );
                        ui.add(egui::Label::new(
                            RichText::new(format!(
                                "{} replies · started by {} · {}",
                                thread.reply_count,
                                thread.created_by_name,
                                format_time(thread.last_message_at)
                            ))
                            .small()
                            .weak(),
                        ));
                    });
                    if row
                        .response
                        .interact(Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        open = Some(thread.clone());
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(thread) = open {
            self.open_thread(thread);
        }
    }

    /// The open thread (ticket #20): its messages only, with a composer. The
    /// message it was started from is quoted at the top when it is still in
    /// the channel's loaded history.
    fn ui_thread(&mut self, ui: &mut Ui) {
        let Some(thread) = self.open_thread.clone() else {
            return;
        };

        // The composer is pinned to the bottom, like the channel view.
        egui::Panel::bottom("thread_input")
            .exact_size(62.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.add_space(6.0);
                glass::composer(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(41.0);
                        let send = ui.add(Button::filled("Send").min_width(72.0));
                        glass::shine(ui, send.rect, 6.0);
                        let send_clicked = send.clicked();
                        let response = ui.add(
                            TextField::new(&mut self.thread_input, "")
                                .hint(format!("Message thread “{}”", thread.title)),
                        );
                        let entered = response.lost_focus() && ctx_input_enter(ui);
                        if entered {
                            response.request_focus();
                        }
                        if entered || send_clicked {
                            self.send_thread_message();
                        }
                    })
                });
            });

        scroll_area(ui.ctx()).stick_to_bottom(true).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.add(Button::text("← Back to messages")).clicked() {
                    self.close_thread();
                }
                ui.label(
                    RichText::new(format!("Thread: {}", thread.title))
                        .heading()
                        .size(16.0),
                );
            });
            ui.label(
                RichText::new(format!(
                    "Started by {} · {} replies",
                    thread.created_by_name, thread.reply_count
                ))
                .small()
                .weak(),
            );
            ui.separator();

            // The message the thread was started from, quoted at the top.
            let me = self.user.as_ref().map(|u| u.id);
            if let Some(parent) = self
                .messages
                .iter()
                .find(|m| m.id == thread.parent_message_id)
                .cloned()
            {
                self.ui_message(ui, &parent, me, true);
            }

            let messages = self.thread_messages.clone();
            for message in &messages {
                self.ui_message(ui, message, me, true);
            }
        });
    }

    // -- role management --------------------------------------------------

    /// The server role-management screen: the role list, the editor for the
    /// selected role, and role assignment per member.
    ///
    /// Everything here is gated on the caller holding MANAGE_ROLES, and the
    /// controls for roles at or above the caller's highest role are disabled,
    /// so the 403s the server returns are not reachable from the UI.
    fn ui_roles(&mut self, ui: &mut Ui) {
        let Some(server) = self.current_server.clone() else {
            self.back_to_chat();
            return;
        };
        // The caller may have lost MANAGE_ROLES through a live change.
        if !self.can_manage_roles() {
            self.back_to_chat();
            return;
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Roles & Permissions").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new(format!(
                "{} — roles below your highest role can be edited",
                server.name
            ))
            .small()
            .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        // Snapshot what the UI reads, so the editor can borrow `self` mutably.
        let roles = self.roles.clone();
        let members = self.members.clone();
        let selected = self.role_editor.as_ref().and_then(|e| e.id);
        let is_owner = self
            .user
            .as_ref()
            .map(|u| u.id == server.owner_id)
            .unwrap_or(false);
        let my_position = self.my_highest_position();
        // A role the caller may manage sits strictly below their highest role.
        let manageable = |role: &Role| is_owner || role.position < my_position;

        // Two columns: the role list on the left, the editor and the member
        // assignment on the right. Nested panels keep the two borrows of
        // `self` sequential.
        let width = ui.available_width();
        let left_w = 300.0_f32.min(width * 0.42);

        // -- left: the role list ------------------------------------------
        let mut action: Option<RoleAction> = None;
        egui::Panel::left("role_list")
            .exact_size(left_w)
            .resizable(false)
            .show(ui, |ui| {
                // The list's fixed inner width, read once: every row fits its
                // name and buttons inside it.
                let list_width = ui.available_width();
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    if ui.add(Button::filled("New role").full_width()).clicked() {
                        action = Some(RoleAction::Create);
                    }
                    ui.add_space(8.0);
                    ui.label(RichText::new("ROLES — top to bottom").small().weak());
                    ui.add_space(4.0);

                    if roles.is_empty() {
                        ui.label(RichText::new("No roles yet.").small().weak());
                    }

                    // Ordered by position, highest first.
                    let ordered = sort_roles(roles.clone());
                    for (index, role) in ordered.iter().enumerate() {
                        let is_selected = selected == Some(role.id);
                        let editable = manageable(role);

                        // An arrow is enabled only if the server would accept
                        // the step: the role and its neighbour are not
                        // @everyone, and a manager may not move a role up
                        // onto a role they cannot manage.
                        let can_up = editable
                            && !role.managed
                            && index > 0
                            && !ordered[index - 1].managed
                            && manageable(&ordered[index - 1]);
                        let can_down = editable
                            && !role.managed
                            && ordered.get(index + 1).is_some_and(|next| !next.managed);

                        let response = role_row(
                            ui,
                            list_width,
                            role,
                            is_selected,
                            editable,
                            can_up,
                            can_down,
                        );
                        if response.edit && editable {
                            action = Some(RoleAction::Edit(role.id));
                        }
                        if response.up && editable {
                            action = Some(RoleAction::MoveUp(role.id));
                        }
                        if response.down && editable {
                            action = Some(RoleAction::MoveDown(role.id));
                        }
                        if response.delete && editable && !role.managed {
                            action = Some(RoleAction::AskDelete(role.id));
                        }
                    }
                });
            });

        // -- right: the editor and member assignment ----------------------
        egui::CentralPanel::default().show(ui, |ui| {
            scroll_area(ui.ctx()).show(ui, |ui| {
                match &mut self.role_editor {
                    None => {
                        ui.add_space(20.0);
                        ui.label(
                            RichText::new("Select a role to edit, or create a new one.").weak(),
                        );
                    }
                    Some(editor) => {
                        let editing_existing = editor.id.is_some();
                        let title = if editing_existing {
                            "Edit role"
                        } else {
                            "New role"
                        };
                        ui.label(RichText::new(title).heading().size(16.0));
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.set_width(220.0);
                            ui.add(TextField::new(&mut editor.name, "Role name").hint("Moderator"));
                        });
                        ui.horizontal(|ui| {
                            ui.set_width(220.0);
                            let position = ui.add(
                                TextField::new(&mut editor.position, "Position")
                                    .hint("higher is above"),
                            );
                            if !editing_existing {
                                position.on_hover_text(
                                    "Leave empty to put the role at the top of the list.",
                                );
                            }
                        });
                        ui.add_space(8.0);

                        ui.label(RichText::new("PERMISSIONS").small().weak());
                        ui.add_space(2.0);
                        // One checkbox per bit in PERMISSION_BITS, in order, so
                        // the flags and the bitset cannot drift apart.
                        for (i, (_, name)) in PERMISSION_BITS.iter().enumerate() {
                            let mut checked = *editor.granted.get(i).unwrap_or(&false);
                            if ui.add(Checkbox::new(&mut checked, *name)).clicked() {
                                editor.granted[i] = checked;
                            }
                        }

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.add(Button::filled("Save")).clicked() {
                                action = Some(RoleAction::Save);
                            }
                            if ui.add(Button::text("Cancel")).clicked() {
                                action = Some(RoleAction::Cancel);
                            }
                        });

                        // Member assignment, only once the role exists.
                        if let Some(role_id) = editor.id {
                            ui.add_space(12.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.label(RichText::new("MEMBERS WITH THIS ROLE").small().weak());
                            ui.add_space(4.0);

                            let mut sorted = members.clone();
                            sorted.sort_by(|a, b| a.username.cmp(&b.username));
                            // The role being edited decides what may be assigned.
                            let role = roles.iter().find(|r| r.id == role_id);
                            let enabled = role.map(manageable).unwrap_or(false);
                            for member in &sorted {
                                let mut has = member.role_ids.contains(&role_id);
                                let mut toggle = ui.add_enabled(
                                    enabled,
                                    Checkbox::new(&mut has, &member.username),
                                );
                                if !enabled {
                                    toggle = toggle.on_hover_text(
                                        "This role is at or above your highest role.",
                                    );
                                }
                                if toggle.clicked() {
                                    action = Some(RoleAction::Assign {
                                        user_id: member.user_id,
                                        role_id,
                                        add: has,
                                    });
                                }
                            }
                        }
                    }
                }
            });
        });

        // -- apply what the user asked for --------------------------------
        if let Some(action) = action {
            self.apply_role_action(&server, action);
        }
    }

    /// The channel-settings screen: per-channel role overrides (ticket #43).
    ///
    /// One row per role in the server, one allow/deny/inherit select per
    /// channel-level permission. Only shown to users who may manage roles;
    /// the server enforces the same rules, so a role at or above the caller's
    /// highest role gets its selects disabled.
    fn ui_channel_overrides(&mut self, ui: &mut Ui) {
        let Some(server) = self.current_server.clone() else {
            self.back_to_chat();
            return;
        };
        // The caller may have lost MANAGE_ROLES through a live change.
        if !self.can_manage_roles() {
            self.back_to_chat();
            return;
        }

        let channel_name = self
            .current_channel
            .as_ref()
            .map(|c| format!("{} {}", channel_marker(c.kind), c.name))
            .unwrap_or_else(|| "Channel".into());

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Channel settings").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new(format!(
                "{} — {} — choose what each role may do in this channel",
                server.name, channel_name
            ))
            .small()
            .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        if self.channel_overrides_editor.is_none() {
            ui.label(RichText::new("Loading channel settings…").small().weak());
            return;
        }

        // One column per channel-level permission, one row per role. The
        // grid is wider than the panel, so it scrolls in both directions.
        let mut save = false;
        let mut cancel = false;
        if let Some(editor) = self.channel_overrides_editor.as_mut() {
            egui::ScrollArea::both().show(ui, |ui| {
                egui::Grid::new("channel_overrides_grid")
                    .num_columns(1 + CHANNEL_PERMISSION_BITS.len())
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Role");
                        for (_, label) in CHANNEL_PERMISSION_BITS {
                            ui.strong(*label);
                        }
                        ui.end_row();

                        for row in editor.rows.iter_mut() {
                            ui.label(&row.role_name);
                            let manageable = row.manageable;
                            for (i, _) in CHANNEL_PERMISSION_BITS.iter().enumerate() {
                                let response = ui.scope(|ui| {
                                    ui.set_width(110.0);
                                    let select = Select::new(&mut row.states[i], "")
                                        .option(OverrideState::Inherit, "Inherit")
                                        .option(OverrideState::Allow, "Allow")
                                        .option(OverrideState::Deny, "Deny");
                                    let mut response = ui.add_enabled(manageable, select);
                                    if !manageable {
                                        response = response.on_hover_text(
                                            "This role is at or above your highest role.",
                                        );
                                    }
                                    response
                                });
                                let _ = response;
                            }
                            ui.end_row();
                        }
                    });
            });
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add(Button::filled("Save")).clicked() {
                save = true;
            }
            if ui.add(Button::text("Cancel")).clicked() {
                cancel = true;
            }
        });
        if save {
            if let Some(editor) = &self.channel_overrides_editor {
                self.net.send(Command::SaveChannelOverrides {
                    server_id: server.id,
                    channel_id: editor.channel_id,
                    overrides: editor.request(),
                });
            }
        }
        if cancel {
            self.back_to_chat();
        }
    }

    /// Turn a UI action into the matching server command.
    fn apply_role_action(&mut self, server: &Server, action: RoleAction) {
        match action {
            RoleAction::Create => {
                self.role_editor = Some(RoleEditor::new_role());
            }
            RoleAction::Edit(role_id) => {
                if let Some(role) = self.roles.iter().find(|r| r.id == role_id) {
                    self.role_editor = Some(RoleEditor::from_role(role));
                }
            }
            RoleAction::Cancel => {
                self.role_editor = None;
            }
            RoleAction::Save => {
                let Some(editor) = self.role_editor.take() else {
                    return;
                };
                let name = editor.name.trim().to_string();
                if name.is_empty() {
                    self.toasts.add(Toast::new("Enter a role name."));
                    // Put the half-finished editor back.
                    self.role_editor = Some(editor);
                    return;
                }
                let position = editor.position.trim().parse::<i64>().ok();
                let permissions = editor.permissions();
                match editor.id {
                    Some(role_id) => self.net.send(Command::UpdateRole {
                        server_id: server.id,
                        role_id,
                        name,
                        permissions: permissions.bits(),
                        position: position.unwrap_or(0),
                    }),
                    None => self.net.send(Command::CreateRole {
                        server_id: server.id,
                        name,
                        permissions: permissions.bits(),
                        position,
                    }),
                }
            }
            RoleAction::AskDelete(role_id) => {
                self.confirm_delete_role = Some(role_id);
            }
            RoleAction::MoveUp(role_id) => self.move_role(server, role_id, true),
            RoleAction::MoveDown(role_id) => self.move_role(server, role_id, false),
            RoleAction::Assign {
                user_id,
                role_id,
                add,
            } => {
                // The endpoint replaces the member's whole role list, so send
                // the current list with this role added or removed.
                let current: Vec<Uuid> = self
                    .members
                    .iter()
                    .find(|m| m.user_id == user_id)
                    .map(|m| m.role_ids.clone())
                    .unwrap_or_default();
                let mut role_ids = current;
                if add {
                    if !role_ids.contains(&role_id) {
                        role_ids.push(role_id);
                    }
                } else {
                    role_ids.retain(|id| *id != role_id);
                }
                self.net.send(Command::SetMemberRoles {
                    server_id: server.id,
                    user_id,
                    role_ids,
                });
            }
        }
    }

    /// Move a role one step up or down the list. The server swaps it with its
    /// neighbour in one request, so the order is never half changed; the arrows
    /// are disabled where that would not be allowed.
    fn move_role(&mut self, server: &Server, role_id: Uuid, up: bool) {
        self.net.send(Command::MoveRole {
            server_id: server.id,
            role_id,
            up,
        });
    }

    // -- server settings --------------------------------------------------

    /// The server-settings screen: the verification level (owner or
    /// MANAGE_SERVER) and the audit log (View Audit Log). Each section is
    /// gated so the 403 the server returns stays out of the interface.
    fn ui_server_settings(&mut self, ui: &mut Ui) {
        let Some(server) = self.current_server.clone() else {
            self.back_to_chat();
            return;
        };
        // The caller may have lost their permissions through a live change.
        let can_manage = self.can_manage_server();
        let can_audit = self.can_view_audit_log();
        if !can_manage && !can_audit {
            self.back_to_chat();
            return;
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Server Settings").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(RichText::new(server.name.clone()).small().weak());
        ui.separator();
        ui.add_space(6.0);

        scroll_area(ui.ctx()).show(ui, |ui| {
            if can_manage {
                self.ui_verification_settings(ui, &server);
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(6.0);
                self.ui_welcome_settings(ui, &server);
            }
            if can_audit {
                if can_manage {
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(6.0);
                }
                self.ui_audit_log(ui);
            }
        });
    }

    fn ui_verification_settings(&mut self, ui: &mut Ui, server: &Server) {
        ui.label(RichText::new("Verification").heading().size(16.0));
        ui.label(
            RichText::new(
                "The level new members must meet before they may post in this server. \
                 The owner and members who hold a role are always exempt.",
            )
            .small()
            .weak(),
        );
        ui.add_space(8.0);

        let levels = [
            (VerificationLevel::None, "None — anyone may post"),
            (
                VerificationLevel::AccountAge,
                "Account age — accounts must be at least this old",
            ),
            (
                VerificationLevel::Membership,
                "Membership — members must have been here for at least this long",
            ),
        ];
        for (level, label) in levels {
            if ui
                .radio(self.settings_level == level, RichText::new(label))
                .clicked()
            {
                self.settings_level = level;
            }
        }

        if self.settings_level != VerificationLevel::None {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Minimum duration:").strong());
                ui.add(TextField::new(&mut self.settings_duration, "").hint("seconds"));
            });
            // Show the parsed duration in human form, so the owner sees what
            // they typed.
            if let Ok(secs) = self.settings_duration.trim().parse::<i64>() {
                if secs > 0 {
                    ui.label(
                        RichText::new(format!("That is {}.", format_duration(secs)))
                            .small()
                            .weak(),
                    );
                }
            }
        }

        ui.add_space(12.0);
        // Nothing to save while the form matches the server's current state.
        let unchanged = self.settings_level == server.verification_level
            && (self.settings_level == VerificationLevel::None
                || self.settings_duration.trim().parse::<i64>().ok()
                    == Some(server.verification_duration_secs));
        if ui
            .add_enabled(!unchanged, Button::filled("Save"))
            .on_hover_text(if unchanged {
                "Nothing has changed"
            } else {
                "Apply the verification level to this server"
            })
            .clicked()
        {
            let duration_secs = if self.settings_level == VerificationLevel::None {
                0
            } else {
                self.settings_duration.trim().parse::<i64>().unwrap_or(0)
            };
            if self.settings_level != VerificationLevel::None && duration_secs <= 0 {
                self.toasts
                    .add(Toast::new("Enter a duration in seconds greater than 0."));
            } else {
                self.net.send(Command::UpdateVerification {
                    server_id: server.id,
                    level: self.settings_level,
                    duration_secs,
                });
                self.toasts.add(Toast::new("Verification level updated."));
            }
        }
    }

    /// The moderation actions taken on the server, newest first.
    fn ui_audit_log(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Audit log").heading().size(16.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Refresh")).clicked() {
                self.load_audit_log(None);
            }
        });
        if self.audit_entries.is_empty() {
            ui.label(RichText::new("No moderation actions recorded.").weak());
        }
        for entry in &self.audit_entries {
            ui.add_space(6.0);
            let action = match entry.action {
                ModerationAction::Timeout => "timed out",
                ModerationAction::TimeoutRemoval => "ended the timeout of",
                ModerationAction::Ban => "banned",
                ModerationAction::Unban => "unbanned",
            };
            let line = format!("{} {action} {}", entry.actor_name, entry.target_name);
            ui.add(egui::Label::new(RichText::new(line)).wrap());
            ui.label(
                RichText::new(format_local_time(entry.created_at))
                    .small()
                    .weak(),
            );
            if let Some(reason) = &entry.reason {
                let reason = RichText::new(format!("Reason: {reason}")).small();
                ui.add(egui::Label::new(reason).wrap());
            }
        }
        if self.audit_has_more {
            ui.add_space(6.0);
            if ui.add(Button::text("Load older entries")).clicked() {
                self.load_audit_log(self.audit_entries.last().map(|e| e.id));
            }
        }
    }

    /// The welcome-screen form: description, suggested channels and whether
    /// new members see it.
    fn ui_welcome_settings(&mut self, ui: &mut Ui, server: &Server) {
        ui.label(RichText::new("Welcome screen").heading().size(16.0));
        ui.label(
            RichText::new("New members see it when they first enter the server.")
                .small()
                .weak(),
        );
        ui.add_space(8.0);
        let Some(editor) = self.welcome_editor.as_mut() else {
            ui.label(RichText::new("Loading\u{2026}").weak());
            return;
        };
        ui.checkbox(
            &mut editor.enabled,
            "Show the welcome screen to new members",
        );
        ui.add_space(4.0);
        ui.add(TextField::new(&mut editor.description, "Short description").multiline(3));
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!("Suggested channels (up to {MAX_WELCOME_CHANNELS})")).strong(),
        );
        for channel in &self.channels {
            let picked = editor.channels.iter().position(|(id, _)| *id == channel.id);
            let mut checked = picked.is_some();
            let full = editor.channels.len() >= MAX_WELCOME_CHANNELS;
            let label = format!("{} {}", channel_marker(channel.kind), channel.name);
            if ui
                .add_enabled(checked || !full, egui::Checkbox::new(&mut checked, label))
                .changed()
            {
                match picked {
                    Some(at) => {
                        editor.channels.remove(at);
                    }
                    None => editor.channels.push((channel.id, String::new())),
                }
            }
            if let Some((_, line)) = editor.channels.iter_mut().find(|(id, _)| *id == channel.id) {
                ui.indent(channel.id, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(line)
                            .hint_text("What this channel is for")
                            .char_limit(MAX_WELCOME_LINE)
                            .desired_width(320.0),
                    );
                });
            }
        }
        ui.add_space(12.0);
        if ui.add(Button::filled("Save welcome screen")).clicked() {
            // Shown in the order of the channel list.
            let channels = self
                .channels
                .iter()
                .filter_map(|c| editor.channels.iter().find(|(id, _)| *id == c.id))
                .map(|(channel_id, line)| WelcomeSuggestion {
                    channel_id: *channel_id,
                    line: line.clone(),
                })
                .collect();
            self.net.send(Command::SaveWelcome {
                server_id: server.id,
                request: UpdateWelcomeRequest {
                    enabled: editor.enabled,
                    description: editor.description.clone(),
                    channels,
                },
            });
        }
    }

    // -- scheduled events -------------------------------------------------

    /// The scheduled-events screen: the server's upcoming events, soonest
    /// first. Every member may see them and mark interest; creating, editing
    /// and cancelling need [`Permissions::MANAGE_EVENTS`], which the screen
    /// gates so the 403s the server returns stay out of the interface.
    fn ui_events(&mut self, ui: &mut Ui) {
        let Some(server) = self.current_server.clone() else {
            self.back_to_chat();
            return;
        };

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Scheduled Events").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new(format!("{} — upcoming events", server.name))
                .small()
                .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        let can_manage = self.can_manage_events();
        let me = self.user.as_ref().map(|u| u.id);
        // Snapshot what the UI reads so the editor can borrow `self` mutably.
        let events = self.events.clone();
        let channels = self.channels.clone();

        let mut action: Option<EventAction> = None;

        scroll_area(ui.ctx()).show(ui, |ui| {
            if can_manage {
                if ui.add(Button::filled("New event")).clicked() {
                    action = Some(EventAction::Create);
                }
                ui.add_space(8.0);
            }

            if events.is_empty() {
                ui.label(RichText::new("No upcoming events.").weak());
            }

            // Soonest first, so the next thing happening is at the top.
            let mut ordered = events.clone();
            ordered.sort_by_key(|e| e.starts_at);
            for event in &ordered {
                self.ui_event_card(ui, event, me, can_manage, &channels, &mut action);
            }
        });

        if let Some(action) = action {
            self.apply_event_action(&server, action);
        }
    }

    /// The onboarding screen: the server's welcome questions. Members answer
    /// them to receive roles; the owner (or anyone with MANAGE_ROLES) can also
    /// manage the questions here.
    fn ui_onboarding(&mut self, ui: &mut Ui) {
        let Some(server) = self.current_server.clone() else {
            self.back_to_chat();
            return;
        };

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Onboarding").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new(format!("{} — welcome questions", server.name))
                .small()
                .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        let can_manage = self.can_manage_roles();
        // Snapshot what the UI reads so the answer form can borrow `self` mutably.
        let status = self.onboarding.clone();

        let mut action: Option<OnboardingAction> = None;

        scroll_area(ui.ctx()).show(ui, |ui| {
            let Some(status) = &status else {
                ui.label(RichText::new("Loading onboarding…").weak());
                return;
            };

            if can_manage {
                if ui.add(Button::filled("New question")).clicked() {
                    action = Some(OnboardingAction::CreateQuestion);
                }
                ui.add_space(8.0);
            }

            if status.questions.is_empty() {
                ui.label(RichText::new("No onboarding questions yet.").weak());
            } else {
                for question in &status.questions {
                    self.ui_onboarding_question_card(ui, question, can_manage, &mut action);
                }

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(6.0);

                if status.completed {
                    ui.label(RichText::new("You have completed onboarding. Thank you!").strong());
                } else {
                    ui.label(RichText::new("Answer the questions to get your roles:").strong());
                    self.ui_onboarding_answers(ui, &status.questions);
                    ui.add_space(12.0);
                    let all_answered = status
                        .questions
                        .iter()
                        .all(|q| self.onboarding_answers.contains_key(&q.id));
                    let button = Button::filled("Complete onboarding");
                    if ui.add_enabled(all_answered, button).clicked() {
                        let answers: Vec<OnboardingAnswer> = status
                            .questions
                            .iter()
                            .map(|q| OnboardingAnswer {
                                question_id: q.id,
                                option_id: self.onboarding_answers[&q.id],
                            })
                            .collect();
                        action = Some(OnboardingAction::Complete(answers));
                    }
                }
            }
        });

        if let Some(action) = action {
            self.apply_onboarding_action(&server, action);
        }
    }

    /// Render the answer form: one row of option buttons per question. Picking
    /// an option records it in `onboarding_answers`.
    fn ui_onboarding_answers(&mut self, ui: &mut Ui, questions: &[OnboardingQuestion]) {
        for question in questions {
            ui.add_space(8.0);
            ui.label(RichText::new(&question.prompt).strong());
            ui.horizontal_wrapped(|ui| {
                for option in &question.options {
                    let selected = self.onboarding_answers.get(&question.id) == Some(&option.id);
                    let label = if selected {
                        format!("✓ {}", option.label)
                    } else {
                        option.label.clone()
                    };
                    let button = if selected {
                        Button::filled(label)
                    } else {
                        Button::tonal(label)
                    };
                    if ui.add(button).clicked() {
                        self.onboarding_answers.insert(question.id, option.id);
                    }
                }
            });
        }
    }

    /// One onboarding question card: the prompt and its options with the role
    /// each grants, plus a delete button when the caller may manage questions.
    fn ui_onboarding_question_card(
        &mut self,
        ui: &mut Ui,
        question: &OnboardingQuestion,
        can_manage: bool,
        action: &mut Option<OnboardingAction>,
    ) {
        let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
        egui::Frame::default()
            .fill(colors.surface)
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&question.prompt).strong());
                    if can_manage {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(IconButton::new(icon::DELETE, "Delete question"))
                                .clicked()
                            {
                                *action = Some(OnboardingAction::AskDeleteQuestion(question.id));
                            }
                        });
                    }
                });
                ui.add_space(4.0);
                for option in &question.options {
                    let role_name = self
                        .roles
                        .iter()
                        .find(|r| r.id == option.role_id)
                        .map(|r| r.name.as_str())
                        .unwrap_or("unknown role");
                    ui.label(RichText::new(format!("• {} → {}", option.label, role_name)).small());
                }
            });
        ui.add_space(6.0);
    }

    /// Turn a UI action into the matching server command.
    fn apply_onboarding_action(&mut self, server: &Server, action: OnboardingAction) {
        match action {
            OnboardingAction::CreateQuestion => {
                self.onboarding_editor = Some(OnboardingQuestionEditor::new_question());
            }
            OnboardingAction::AskDeleteQuestion(question_id) => {
                self.confirm_delete_question = Some(question_id);
            }
            OnboardingAction::Complete(answers) => {
                self.net.send(Command::CompleteOnboarding {
                    server_id: server.id,
                    request: CompleteOnboardingRequest { answers },
                });
            }
        }
    }

    /// One event card: what it is, when it starts, where, who is going, and
    /// the management buttons when the caller may manage events.
    fn ui_event_card(
        &mut self,
        ui: &mut Ui,
        event: &ScheduledEvent,
        me: Option<Uuid>,
        can_manage: bool,
        channels: &[Channel],
        action: &mut Option<EventAction>,
    ) {
        let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
        let going = me.map(|id| event.interested.contains(&id)).unwrap_or(false);

        egui::Frame::default()
            .fill(colors.surface)
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&event.name).heading().size(16.0));
                        ui.label(
                            RichText::new(format_local_time(event.starts_at)).color(colors.primary),
                        );
                        if !event.description.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&event.description)).wrap());
                        }
                        // Where: the channel it points at, the free-text
                        // place, or both when each is set.
                        let channel_text = event.channel_id.and_then(|cid| {
                            channels
                                .iter()
                                .find(|c| c.id == cid)
                                .map(|c| format!("#{}", c.name))
                        });
                        let place_text = event.place.clone().filter(|p| !p.is_empty());
                        let where_text = match (channel_text, place_text) {
                            (Some(channel), Some(place)) => format!("{channel} at {place}"),
                            (Some(channel), None) => channel,
                            (None, Some(place)) => place,
                            (None, None) => "somewhere".to_string(),
                        };
                        ui.label(RichText::new(format!("Where: {where_text}")).small().weak());
                        ui.label(
                            RichText::new(format!("Hosted by {}", event.created_by_name))
                                .small()
                                .weak(),
                        );
                    });

                    ui.add_space(12.0);
                    // Right-hand column: interest first, then management.
                    ui.with_layout(Layout::top_down(Align::RIGHT), |ui| {
                        let label = if going { "Going ✓" } else { "I'm going" };
                        let btn = if going {
                            Button::tonal(label)
                        } else {
                            Button::filled(label)
                        };
                        if ui.add(btn).clicked() {
                            *action = Some(EventAction::ToggleInterest(event.id, !going));
                        }
                        ui.label(
                            RichText::new(format!("{} going", event.interested.len()))
                                .small()
                                .weak(),
                        );
                        if can_manage {
                            if ui.add(Button::text("Edit")).clicked() {
                                *action = Some(EventAction::Edit(event.id));
                            }
                            if ui.add(Button::text("Cancel event")).clicked() {
                                *action = Some(EventAction::AskDelete(event.id));
                            }
                        }
                    });
                });
            });
        ui.add_space(6.0);
    }

    /// Turn a UI action into the matching server command.
    fn apply_event_action(&mut self, server: &Server, action: EventAction) {
        match action {
            EventAction::Create => {
                self.event_editor = Some(EventEditor::new_event());
            }
            EventAction::Edit(event_id) => {
                if let Some(event) = self.events.iter().find(|e| e.id == event_id) {
                    self.event_editor = Some(EventEditor::from_event(event));
                }
            }
            EventAction::Save => {
                let Some(editor) = self.event_editor.take() else {
                    return;
                };
                let name = editor.name.trim().to_string();
                if name.is_empty() {
                    self.toasts.add(Toast::new("Enter an event name."));
                    self.event_editor = Some(editor);
                    return;
                }
                // Parse the local date and time into Unix milliseconds.
                let Some(starts_at) = parse_local_time(&editor.date, &editor.time) else {
                    self.toasts
                        .add(Toast::new("Enter a valid start date and time."));
                    self.event_editor = Some(editor);
                    return;
                };
                let description = editor.description.trim().to_string();
                let place = editor.place.trim().to_string();
                match editor.id {
                    Some(event_id) => {
                        // An absent `channel_id` means "keep", so clearing the
                        // channel needs the explicit flag.
                        let clear_channel = editor.channel_id.is_none();
                        let request = UpdateEventRequest {
                            name: Some(name),
                            description: Some(description),
                            starts_at: Some(starts_at),
                            channel_id: editor.channel_id,
                            clear_channel,
                            // An empty string clears the place; an absent
                            // `place` keeps the current one.
                            place: Some(place),
                        };
                        self.net.send(Command::UpdateEvent {
                            server_id: server.id,
                            event_id,
                            request,
                        });
                    }
                    None => {
                        let request = CreateEventRequest {
                            name,
                            description,
                            starts_at,
                            channel_id: editor.channel_id,
                            place: if place.is_empty() { None } else { Some(place) },
                        };
                        self.net.send(Command::CreateEvent {
                            server_id: server.id,
                            request,
                        });
                    }
                }
                self.event_editor = None;
            }
            EventAction::AskDelete(event_id) => {
                self.confirm_delete_event = Some(event_id);
            }
            EventAction::ToggleInterest(event_id, interested) => {
                self.net.send(Command::SetEventInterest {
                    server_id: server.id,
                    event_id,
                    interested,
                });
            }
        }
    }

    // -- activities (ticket #17) ------------------------------------------

    /// The Activities screen for the current channel: the Activities already
    /// running here, and the catalogue of Activities that can be started. An
    /// Activity is a web app run in a sandboxed companion window; the server
    /// checks that the caller may view the channel before adding them as a
    /// participant (NFR-2).
    fn ui_activities(&mut self, ui: &mut Ui) {
        let Some(channel) = self.current_channel.clone() else {
            self.back_to_chat();
            return;
        };

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Activities").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new(format!("#{} — embedded games and apps", channel.name))
                .small()
                .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        // Snapshot what the UI reads so the buttons can borrow `self` mutably.
        let running = self.running_activities.clone();
        let catalogue = self.activities.clone();
        let open_activity_id = self.activity_window.as_ref().map(|w| w.activity_id);

        let mut action: Option<ActivityAction> = None;

        scroll_area(ui.ctx()).show(ui, |ui| {
            // Activities already running in this channel.
            ui.label(RichText::new("Running now").strong());
            ui.add_space(4.0);
            if running.is_empty() {
                ui.label(RichText::new("Nothing is running in this channel yet.").weak());
            }
            for running_activity in &running {
                let is_open = open_activity_id == Some(running_activity.activity.id);
                self.ui_running_activity_card(ui, running_activity, is_open, &mut action);
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(6.0);

            // The catalogue of Activities that can be started here.
            ui.label(RichText::new("Available").strong());
            ui.add_space(4.0);
            if catalogue.is_empty() {
                ui.label(RichText::new("No Activities are registered yet.").weak());
            }
            for activity in &catalogue {
                self.ui_activity_card(ui, activity, &mut action);
            }
        });

        if let Some(action) = action {
            match action {
                ActivityAction::Start(activity) => self.start_activity(&activity),
            }
        }
    }

    /// One card for an Activity already running in the channel: its name, who
    /// is taking part, and a button to open (or re-open) its window.
    fn ui_running_activity_card(
        &mut self,
        ui: &mut Ui,
        running_activity: &RunningActivity,
        is_open: bool,
        action: &mut Option<ActivityAction>,
    ) {
        let activity = running_activity.activity.clone();
        let participants = running_activity.participants.clone();
        let names: Vec<String> = participants.iter().map(|p| p.username.clone()).collect();

        Card::new().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&activity.name).strong());
                    if !activity.description.is_empty() {
                        ui.label(RichText::new(&activity.description).small().weak());
                    }
                    let who = if names.is_empty() {
                        "no one yet".to_string()
                    } else {
                        names.join(", ")
                    };
                    ui.label(RichText::new(format!("Taking part: {who}")).small());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if is_open { "Open" } else { "Join" };
                    if ui.add(Button::filled(label)).clicked() {
                        *action = Some(ActivityAction::Start(activity.clone()));
                    }
                });
            });
        });
        ui.add_space(6.0);
    }

    /// One card for a catalogue Activity: its name, description and a button
    /// to start it in the channel.
    fn ui_activity_card(
        &mut self,
        ui: &mut Ui,
        activity: &Activity,
        action: &mut Option<ActivityAction>,
    ) {
        Card::new().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&activity.name).strong());
                    if !activity.description.is_empty() {
                        ui.label(RichText::new(&activity.description).small().weak());
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::filled("Start")).clicked() {
                        *action = Some(ActivityAction::Start(activity.clone()));
                    }
                });
            });
        });
        ui.add_space(6.0);
    }

    // -- message search ---------------------------------------------------

    /// The message-search screen: a search box and the matching messages the
    /// caller may see, across channels and direct messages. Clicking a result
    /// opens it in context. The server filters results by permission, so only
    /// messages the caller may view ever appear (NFR-2).
    fn ui_search(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Search").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.label(
            RichText::new("Search the messages you can see, across channels and direct messages.")
                .small()
                .weak(),
        );
        ui.separator();
        ui.add_space(6.0);

        // The search box. Enter or the button runs the search.
        let mut run = false;
        ui.horizontal(|ui| {
            // The Search button is added first so it keeps its width; the
            // field asks for every pixel that is left and fills the rest.
            let search_clicked = ui.add(Button::filled("Search")).clicked();
            let field = TextField::new(&mut self.search_query, "Search messages")
                .hint("type a word or phrase");
            let response = ui.add(field);
            let enter = ctx_input_enter(ui);
            if (response.has_focus() && enter) || search_clicked {
                run = true;
            }
        });
        if run {
            let query = self.search_query.trim().to_string();
            if !query.is_empty() {
                self.search_busy = true;
                self.net.send(Command::SearchMessages { query });
            }
        }
        ui.add_space(8.0);

        // The results.
        if self.search_busy {
            ui.label(RichText::new("Searching…").small().weak());
            return;
        }
        if !self.search_ran {
            ui.label(
                RichText::new("Type a word or phrase above to search.")
                    .small()
                    .weak(),
            );
            return;
        }
        if self.search_results.is_empty() {
            ui.label(RichText::new("No messages found.").small().weak());
            return;
        }

        // Snapshot the results so the jump can borrow `self` mutably.
        let results = self.search_results.clone();
        let mut clicked: Option<SearchHit> = None;
        scroll_area(ui.ctx()).show(ui, |ui| {
            for hit in &results {
                let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
                let place = match &hit.place {
                    SearchPlace::Channel {
                        channel_name,
                        server_name,
                        ..
                    } => format!("#{} · {}", channel_name, server_name),
                    SearchPlace::Post {
                        channel_name,
                        server_name,
                        post_title,
                        ..
                    } => format!("{} · #{} · {}", post_title, channel_name, server_name),
                    SearchPlace::Dm { with_username, .. } => {
                        format!("DM with {}", with_username)
                    }
                };
                let frame = egui::Frame::default()
                    .fill(colors.surface)
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 8));
                let frame_response = frame.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&hit.author_name).strong());
                        ui.label(RichText::new(&place).small().weak());
                        ui.label(
                            RichText::new(format_local_time(hit.created_at))
                                .small()
                                .weak(),
                        );
                    });
                    ui.add(egui::Label::new(RichText::new(quote_excerpt(&hit.content))).wrap());
                });
                // Make the whole card clickable: open the message in context.
                // The id must be unique per hit: `hit.id` is a per-table
                // message id, so a channel message and a DM message can share
                // the same number. Including the place keeps the two apart,
                // or egui would treat the second card as the first.
                let place_key = match &hit.place {
                    SearchPlace::Channel { channel_id, .. } => format!("c{channel_id}"),
                    SearchPlace::Post { post_id, .. } => format!("p{post_id}"),
                    SearchPlace::Dm {
                        conversation_id, ..
                    } => format!("d{conversation_id}"),
                };
                let click = ui.interact(
                    frame_response.response.rect,
                    ui.scope_id().with((hit.id, place_key)),
                    Sense::click(),
                );
                if click.hovered() {
                    ui.painter().rect_stroke(
                        frame_response.response.rect,
                        6.0,
                        egui::Stroke::new(1.0, BRAND),
                        egui::StrokeKind::Outside,
                    );
                }
                if click.clicked() {
                    clicked = Some(hit.clone());
                }
                ui.add_space(6.0);
            }
        });
        if let Some(hit) = clicked {
            self.jump_to_hit(hit);
        }
    }

    // -- dialogs ----------------------------------------------------------

    fn ui_dialogs(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();

        // Voice settings (ticket #26): push-to-talk mode and its key.
        if self.voice_settings_open {
            self.ui_voice_settings(ui);
        }

        // The welcome screen of a server just joined.
        if let Some(screen) = self.welcome.clone().filter(|w| w.show) {
            let name = self
                .current_server
                .as_ref()
                .map(|s| s.name.clone())
                .unwrap_or_default();
            let mut open = true;
            let mut picked: Option<Uuid> = None;
            let chosen = Dialog::new(&mut open, format!("Welcome to {name}"))
                .action("Got it", ())
                .show_with(ui, |ui| {
                    ui.set_width(360.0);
                    ui.add(egui::Label::new(&screen.description).wrap());
                    for channel in &screen.channels {
                        ui.add_space(8.0);
                        let label = format!("{} {}", channel_marker(channel.kind), channel.name);
                        if ui.add(Button::tonal(label).full_width()).clicked() {
                            picked = Some(channel.channel_id);
                        }
                        if !channel.line.is_empty() {
                            ui.add(
                                egui::Label::new(RichText::new(&channel.line).small().weak())
                                    .wrap(),
                            );
                        }
                    }
                });
            if let Some(channel) = picked.and_then(|id| self.channels.iter().find(|c| c.id == id)) {
                let channel = channel.clone();
                self.back_to_chat();
                self.select_channel(channel);
                self.dismiss_welcome();
            } else if chosen.is_some() || !open {
                self.dismiss_welcome();
            }
        }

        // The "add a server" menu.
        let mut add = self.show_add;
        let chosen = Dialog::new(&mut add, "Add a server")
            .message("Create a new server for one of your games, or join one with an invite.")
            .action("Create a server", "create")
            .action("Join a server", "join")
            .cancel("Close")
            .show(ui);
        self.show_add = add;
        match chosen {
            Some("create") => self.show_create_server = true,
            Some("join") => self.show_join = true,
            _ => {}
        }

        // Create a server.
        let mut create = self.show_create_server;
        let chosen = Dialog::new(&mut create, "Create a server")
            .action("Create", ())
            .cancel("Cancel")
            .show_with(ui, |ui| {
                ui.add(TextField::new(&mut self.create_server_name, "Server name").hint("My Game"));
            });
        self.show_create_server = create;
        if chosen.is_some() {
            let name = std::mem::take(&mut self.create_server_name);
            if !name.trim().is_empty() {
                self.net.send(Command::CreateServer { name });
            }
        }

        // Join a server.
        let mut join = self.show_join;
        let chosen = Dialog::new(&mut join, "Join a server")
            .action("Join", ())
            .cancel("Cancel")
            .show_with(ui, |ui| {
                ui.add(
                    TextField::new(&mut self.join_input, "Invite code or link")
                        .hint("paste the code or carbonis://join/… link"),
                );
            });
        self.show_join = join;
        if chosen.is_some() {
            let input = std::mem::take(&mut self.join_input);
            if !invite_code_from_input(&input).is_empty() {
                self.net.send(Command::JoinInvite { input });
            }
        }

        // Choosing how long to time a member out for.
        if self.timeout_target.is_some() {
            let name = self
                .members
                .iter()
                .find(|m| Some(m.user_id) == self.timeout_target)
                .map(|m| m.username.clone())
                .unwrap_or_else(|| "this member".into());
            let mut open = true;
            let chosen = Dialog::new(&mut open, format!("Time out {name}"))
                .message(
                    "They can read the server but cannot post, react or speak until the timeout ends.",
                )
                .action("Time out", ())
                .cancel("Never mind")
                .show_with(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (label, secs) in TIMEOUT_PRESETS {
                            let button = if self.timeout_duration_secs == *secs {
                                Button::filled(*label)
                            } else {
                                Button::tonal(*label)
                            };
                            if ui.add(button).clicked() {
                                self.timeout_duration_secs = *secs;
                                self.timeout_minutes_text = (secs / 60).to_string();
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Minutes:");
                        ui.add(TextField::new(&mut self.timeout_minutes_text, "").hint("10"));
                    });
                    ui.add_space(4.0);
                    match parse_timeout_minutes(&self.timeout_minutes_text) {
                        Ok(minutes) => {
                            self.timeout_duration_secs = minutes * 60;
                            ui.label(
                                RichText::new(format_duration(self.timeout_duration_secs))
                                    .small()
                                    .weak(),
                            );
                        }
                        Err(message) => {
                            ui.label(
                                RichText::new(message)
                                    .small()
                                    .color(ui.visuals().error_fg_color),
                            );
                        }
                    }
                    ui.add_space(8.0);
                    reason_field(ui, &mut self.moderation_reason);
                });
            // Only close on an answer: `chosen` is `None` on every frame the
            // dialog is simply still open. An invalid length sends nothing and
            // keeps the dialog open, showing the allowed range.
            if chosen.is_some() {
                if let Ok(minutes) = parse_timeout_minutes(&self.timeout_minutes_text) {
                    if let (Some(server), Some(target)) =
                        (self.current_server.as_ref(), self.timeout_target)
                    {
                        self.net.send(Command::TimeoutMember {
                            server_id: server.id,
                            user_id: target,
                            duration_secs: minutes * 60,
                            reason: typed_reason(&self.moderation_reason),
                        });
                    }
                    self.timeout_target = None;
                }
            } else if !open {
                self.timeout_target = None;
            }
        }

        // Ending a timeout early.
        if let Some(target) = self.end_timeout_target {
            let name = self
                .members
                .iter()
                .find(|m| m.user_id == target)
                .map(|m| m.username.clone())
                .unwrap_or_else(|| "this member".into());
            let mut open = true;
            let chosen = Dialog::new(&mut open, format!("End the timeout of {name}"))
                .message("They can post, react and speak again at once.")
                .action("End timeout", ())
                .cancel("Never mind")
                .show_with(ui, |ui| reason_field(ui, &mut self.moderation_reason));
            if chosen.is_some() {
                if let Some(server) = &self.current_server {
                    self.net.send(Command::RemoveTimeout {
                        server_id: server.id,
                        user_id: target,
                        reason: typed_reason(&self.moderation_reason),
                    });
                }
                self.end_timeout_target = None;
            } else if !open {
                self.end_timeout_target = None;
            }
        }

        // Create a channel. The kind decides who may post into it: an
        // announcement channel is read by everyone with access but posted in
        // only by roles holding Post Announcements.
        let mut channel = self.show_create_channel;
        let chosen = Dialog::new(&mut channel, "Create a channel")
            .action("Create", ())
            .cancel("Cancel")
            .show_with(ui, |ui| {
                ui.add(
                    TextField::new(&mut self.create_channel_name, "Channel name")
                        .hint("game-strategy"),
                );
                ui.add_space(4.0);
                // The kind picker is inline radio buttons inside the dialog
                // body. A popup (ComboBox or Select) opens on a layer behind
                // the Dialog, so its options cannot be clicked (#63).
                let mut kind = self.create_channel_kind;
                ui.label(RichText::new("Channel kind").small().weak());
                ui.radio_value(&mut kind, ChannelKind::Text, "Text channel");
                ui.radio_value(&mut kind, ChannelKind::Voice, "Voice channel");
                ui.radio_value(&mut kind, ChannelKind::Announcement, "Announcement channel");
                ui.radio_value(&mut kind, ChannelKind::Forum, "Forum channel");
                ui.radio_value(&mut kind, ChannelKind::Stage, "Stage channel");
                self.create_channel_kind = kind;
                if kind == ChannelKind::Forum {
                    ui.label(
                        RichText::new("Members create titled posts instead of chatting.")
                            .small()
                            .weak(),
                    );
                }
                if kind == ChannelKind::Announcement {
                    ui.label(
                        RichText::new(
                            "Only roles with Post Announcements post here; everyone else reads.",
                        )
                        .small()
                        .weak(),
                    );
                }
                if kind == ChannelKind::Stage {
                    ui.label(
                        RichText::new(
                            "Only invited speakers talk; the audience listens and can raise a hand.",
                        )
                        .small()
                        .weak(),
                    );
                }
            });
        self.show_create_channel = channel;
        if chosen.is_some() {
            let name = std::mem::take(&mut self.create_channel_name);
            let kind = self.create_channel_kind;
            // The next dialog starts on text again.
            self.create_channel_kind = ChannelKind::Text;
            if !name.trim().is_empty() {
                if let Some(server) = &self.current_server {
                    self.net.send(Command::CreateChannel {
                        server_id: server.id,
                        name,
                        kind,
                    });
                }
            }
        } else if !channel {
            // Closed without creating: the next dialog starts on text again.
            self.create_channel_kind = ChannelKind::Text;
        }

        // Stream a game (ticket #29): the window to share and the frame rate.
        // Game audio is not captured yet, and the dialog says so.
        if let Some(mut dialog) = self.stream_dialog.take() {
            let mut open = true;
            let chosen = Dialog::new(&mut open, "Stream a game")
                .action("Start streaming", ())
                .cancel("Cancel")
                .show_with(ui, |ui| {
                    if let Some(err) = &dialog.list_error {
                        ui.label(
                            RichText::new(err)
                                .small()
                                .color(Color32::from_rgb(0xF2, 0xB8, 0xB5)),
                        );
                    } else if dialog.windows.is_empty() {
                        ui.label(
                            RichText::new("No windows are open that can be streamed.")
                                .small()
                                .weak(),
                        );
                    }
                    let mut window = dialog.window;
                    let mut select = Select::new(&mut window, "Window");
                    for w in &dialog.windows {
                        select = select.option(Some(w.id), w.title.clone());
                    }
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(select);
                    });
                    dialog.window = window;
                    ui.add_space(4.0);
                    let mut fps = dialog.fps;
                    let mut select = Select::new(&mut fps, "Frame rate");
                    for rate in stream::FRAME_RATES {
                        select = select.option(rate, format!("{rate} fps"));
                    }
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(select);
                    });
                    dialog.fps = fps;
                    ui.add_space(4.0);
                    ui.label(RichText::new(stream::SHARE_AUDIO_NOTE).small().weak());
                });
            if chosen.is_some() {
                match dialog
                    .window
                    .and_then(|id| dialog.windows.iter().find(|w| w.id == id))
                {
                    Some(w) => {
                        self.voice.start_stream(w.id, w.title.clone(), dialog.fps);
                    }
                    None => {
                        self.toasts.add(Toast::new("Pick a window to stream."));
                        self.stream_dialog = Some(dialog);
                    }
                }
            } else if open {
                self.stream_dialog = Some(dialog);
            }
        }

        // Start a thread from a message (ticket #20): the title of the new
        // thread. The parent message is the one whose Thread button was
        // pressed.
        if let Some((parent_message_id, title)) = self.new_thread.clone() {
            let mut open = true;
            let mut title = title;
            let chosen = Dialog::new(&mut open, "Start a thread")
                .action("Start thread", ())
                .cancel("Cancel")
                .show_with(ui, |ui| {
                    ui.label(
                        RichText::new("The thread will hold replies to this message.")
                            .small()
                            .weak(),
                    );
                    ui.add_space(4.0);
                    ui.add(TextField::new(&mut title, "Thread title").hint("plan the next move"));
                });
            if open {
                // The dialog is still open: keep the draft.
                if let Some((_, draft)) = self.new_thread.as_mut() {
                    *draft = title;
                }
            } else {
                // Closed: create on the action button, discard on cancel.
                if chosen.is_some() {
                    let title = title.trim().to_string();
                    if !title.is_empty() {
                        if let (Some(server), Some(channel)) =
                            (&self.current_server, &self.current_channel)
                        {
                            self.net.send(Command::CreateThread {
                                server_id: server.id,
                                channel_id: channel.id,
                                parent_message_id,
                                title,
                            });
                        }
                    }
                }
                self.new_thread = None;
            }
        }

        // Follow an announcement channel: pick the server and channel the new
        // announcements are copied into, and stop existing copies.
        let mut follow_action: Option<(Command, Uuid)> = None;
        if let Some(editor) = self.follow_editor.clone() {
            let mut open = true;
            let source_name = self
                .channels
                .iter()
                .find(|c| c.id == editor.source_channel_id)
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "this channel".to_string());
            // The servers the caller can copy into: every server they are in
            // except the source one. The server still checks that the caller
            // manages the target server.
            let servers = self.servers.clone();
            let mut follow = false;
            let mut unfollow: Option<(Uuid, Uuid)> = None;
            let mut load_channels: Option<Uuid> = None;
            let follows = self.follows.clone();
            let chosen = Dialog::new(&mut open, "Follow announcements")
                .message(format!(
                    "New announcements from #{source_name} are copied into the channel you pick, \
                     marked with where they came from."
                ))
                .action("Follow", ())
                .cancel("Close")
                .show_with(ui, |ui| {
                    ui.set_width(320.0);
                    ui.label(RichText::new("Copy into:").strong());
                    for server in &servers {
                        if server.id == editor.source_server_id {
                            continue;
                        }
                        let picked = editor.target_server_id == server.id;
                        if ui
                            .selectable_label(picked, server.name.clone())
                            .on_hover_text("Copy new announcements into this server")
                            .clicked()
                        {
                            if let Some(e) = self.follow_editor.as_mut() {
                                e.target_server_id = server.id;
                                // A new server means a new channel pick.
                                e.target_channel_id = Uuid::nil();
                            }
                            // Load the server's channels once, for the picker.
                            if !self
                                .follow_target_channels
                                .iter()
                                .any(|(id, _)| *id == server.id)
                            {
                                load_channels = Some(server.id);
                            }
                        }
                    }
                    // The channels of the picked server, once loaded.
                    if editor.target_server_id != Uuid::nil()
                        && editor.target_server_id != editor.source_server_id
                    {
                        ui.add_space(6.0);
                        ui.label(RichText::new("Channel:").strong());
                        let cached = self
                            .follow_target_channels
                            .iter()
                            .find(|(id, _)| *id == editor.target_server_id)
                            .map(|(_, channels)| channels.clone());
                        match cached {
                            Some(channels) => {
                                for channel in channels.iter().filter(|c| {
                                    !matches!(
                                        c.kind,
                                        ChannelKind::Forum
                                            | ChannelKind::Voice
                                            | ChannelKind::Stage
                                    )
                                }) {
                                    let picked = editor.target_channel_id == channel.id;
                                    let label =
                                        format!("{}{}", channel_marker(channel.kind), channel.name);
                                    if ui
                                        .selectable_label(picked, label)
                                        .on_hover_text("Copy new announcements here")
                                        .clicked()
                                    {
                                        if let Some(e) = self.follow_editor.as_mut() {
                                            e.target_channel_id = channel.id;
                                        }
                                    }
                                }
                            }
                            None => {
                                ui.label(RichText::new("Loading channels...").weak());
                            }
                        }
                    }
                    ui.add_space(6.0);
                    if follows.is_empty() {
                        ui.label(RichText::new("Not followed anywhere yet.").weak());
                    } else {
                        ui.label(RichText::new("Followed into:").strong());
                        for f in &follows {
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "{} / {}",
                                    f.target_server_name, f.target_channel_name
                                ));
                                if ui
                                    .small_button(
                                        RichText::new("Stop")
                                            .color(Color32::from_rgb(0xF2, 0xB8, 0xB5)),
                                    )
                                    .on_hover_text("Stop copying announcements here")
                                    .clicked()
                                {
                                    unfollow = Some((f.target_server_id, f.target_channel_id));
                                }
                            });
                        }
                    }
                });
            if chosen.is_some() {
                follow = true;
            } else if !open {
                self.follow_editor = None;
            }
            if let Some(server_id) = load_channels {
                self.net.send(Command::LoadServerChannels { server_id });
            }
            if follow {
                if editor.target_channel_id == Uuid::nil() {
                    self.toasts
                        .add(Toast::new("Pick a channel to copy announcements into."));
                } else {
                    follow_action = Some((
                        Command::FollowChannel {
                            source_server_id: editor.source_server_id,
                            source_channel_id: editor.source_channel_id,
                            target_server_id: editor.target_server_id,
                            target_channel_id: editor.target_channel_id,
                        },
                        editor.target_channel_id,
                    ));
                }
            }
            if let Some((server_id, channel_id)) = unfollow {
                follow_action = Some((
                    Command::UnfollowChannel {
                        source_server_id: editor.source_server_id,
                        source_channel_id: editor.source_channel_id,
                        target_server_id: server_id,
                        target_channel_id: channel_id,
                    },
                    channel_id,
                ));
            }
        }
        if let Some((command, target)) = follow_action {
            self.net.send(command);
            // Keep the dialog open on the same target so the refreshed list
            // shows the change.
            if let Some(editor) = self.follow_editor.as_mut() {
                editor.target_channel_id = target;
            }
        }

        // Invite link.
        if let Some(invite) = self.invite.clone() {
            let mut open = self.show_invite;
            let link = format!("{INVITE_LINK_PREFIX}{}", invite.code);
            let mut copy = false;
            Dialog::new(&mut open, "Invite link")
                .message(format!(
                    "Share this with anyone you want in {}.",
                    invite.server_name
                ))
                .action("Done", ())
                .show_with(ui, |ui| {
                    ui.label(RichText::new(&invite.code).monospace());
                    ui.label(RichText::new(&link).monospace().small());
                    if ui.button("Copy link").clicked() {
                        copy = true;
                    }
                });
            self.show_invite = open;
            if copy {
                ctx.copy_text(link);
                self.toasts.add(Toast::new("Invite link copied."));
            }
        }

        // Delete a role. Deleting also unassigns it from every member, so it
        // asks first.
        if let Some(role_id) = self.confirm_delete_role {
            let role_name = self
                .roles
                .iter()
                .find(|r| r.id == role_id)
                .map(|r| r.name.clone())
                .unwrap_or_else(|| "this role".to_string());
            let mut open = true;
            let confirmed = Dialog::new(&mut open, "Delete role")
                .message(format!(
                    "Delete \"{role_name}\"? Members will lose it, and the change reaches \
                     them without reconnecting."
                ))
                .action("Delete", ())
                .cancel("Keep")
                .show(ui)
                .is_some();
            if confirmed {
                self.confirm_delete_role = None;
                if let Some(server) = &self.current_server {
                    self.net.send(Command::DeleteRole {
                        server_id: server.id,
                        role_id,
                    });
                }
                if self
                    .role_editor
                    .as_ref()
                    .and_then(|e| e.id)
                    .is_some_and(|id| id == role_id)
                {
                    self.role_editor = None;
                }
            } else if !open {
                self.confirm_delete_role = None;
            }
        }

        // Create or edit a scheduled event. The start time is typed as a local
        // date and time and parsed into Unix milliseconds on save, so the
        // fields never fight the user over formatting while they type.
        let channels_for_editor = self.channels.clone();
        let server_for_editor = self.current_server.clone();
        let mut save_clicked = false;
        let mut editor_open = false;
        if let Some(editor) = self.event_editor.as_mut() {
            let editing_existing = editor.id.is_some();
            let title = if editing_existing {
                "Edit event"
            } else {
                "New event"
            };
            let mut open = true;
            let chosen = Dialog::new(&mut open, title)
                .action("Save", ())
                .cancel("Cancel")
                .show_with(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(TextField::new(&mut editor.name, "Event name").hint("Movie night"));
                    });
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(
                            TextField::new(&mut editor.description, "Description").hint("optional"),
                        );
                    });
                    ui.add_space(4.0);
                    // Date and time on separate rows: two fields side by side
                    // in one horizontal row fight over the keyboard focus.
                    ui.horizontal(|ui| {
                        ui.set_width(130.0);
                        ui.add(TextField::new(&mut editor.date, "Start date").hint("YYYY-MM-DD"));
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.set_width(100.0);
                        ui.add(TextField::new(&mut editor.time, "Start time").hint("HH:MM"));
                    });
                    ui.add_space(4.0);
                    // Channel or place: the event points at a channel, a
                    // free-text place, or neither.
                    let mut select =
                        Select::new(&mut editor.channel_id, "Channel").hint("No channel");
                    select = select.option(None, "No channel".to_string());
                    for channel in &channels_for_editor {
                        select = select.option(Some(channel.id), format!("#{}", channel.name));
                    }
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(select);
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.set_width(280.0);
                        ui.add(
                            TextField::new(&mut editor.place, "Place")
                                .hint("optional, e.g. the lobby"),
                        );
                    });
                });
            editor_open = open;
            save_clicked = chosen.is_some();
        }
        if save_clicked {
            if let Some(server) = &server_for_editor {
                self.apply_event_action(server, EventAction::Save);
            }
        } else if !editor_open {
            // Closed with Cancel or the X: drop the half-finished editor.
            self.event_editor = None;
        }

        // Cancel a scheduled event. Cancelling removes it for everyone, so it
        // asks first.
        if let Some(event_id) = self.confirm_delete_event {
            let event_name = self
                .events
                .iter()
                .find(|e| e.id == event_id)
                .map(|e| e.name.clone())
                .unwrap_or_else(|| "this event".to_string());
            let mut open = true;
            let confirmed = Dialog::new(&mut open, "Cancel event")
                .message(format!(
                    "Cancel \"{event_name}\"? It will disappear from every member's list."
                ))
                .destructive("Cancel event", ())
                .cancel("Keep")
                .show(ui)
                .is_some();
            if confirmed {
                self.confirm_delete_event = None;
                if let Some(server) = &self.current_server {
                    self.net.send(Command::CancelEvent {
                        server_id: server.id,
                        event_id,
                    });
                }
                if self
                    .event_editor
                    .as_ref()
                    .and_then(|e| e.id)
                    .is_some_and(|id| id == event_id)
                {
                    self.event_editor = None;
                }
            } else if !open {
                self.confirm_delete_event = None;
            }
        }

        // The welcome screen: a new member who has not completed onboarding yet
        // sees the questions right away and can answer them here.
        if self.show_welcome {
            let title = match &self.current_server {
                Some(s) => format!("Welcome to {}!", s.name),
                None => "Welcome!".to_string(),
            };
            let mut open = true;
            let mut submit = false;
            let status = self.onboarding.clone();
            let questions: Vec<OnboardingQuestion> = status
                .as_ref()
                .map(|s| s.questions.clone())
                .unwrap_or_default();
            let all_answered = !questions.is_empty()
                && questions
                    .iter()
                    .all(|q| self.onboarding_answers.contains_key(&q.id));
            let chosen = Dialog::new(&mut open, title)
                .message("Answer a few questions to get your roles and unlock channels.")
                .action("Complete onboarding", ())
                .cancel("Later")
                .show_with(ui, |ui| {
                    if questions.is_empty() {
                        ui.label(RichText::new("No questions yet.").weak());
                        return;
                    }
                    scroll_area(ui.ctx()).max_height(320.0).show(ui, |ui| {
                        self.ui_onboarding_answers(ui, &questions);
                    });
                    ui.add_space(8.0);
                    if !all_answered {
                        ui.label(
                            RichText::new("Answer every question to continue.")
                                .small()
                                .weak(),
                        );
                    }
                });
            // The action button only makes sense once every question is
            // answered; re-check here because the dialog cannot disable it.
            // `show_with` returns the answer only in the frame the button is
            // clicked, so submission happens on the click, not automatically.
            if chosen.is_some() && all_answered {
                submit = true;
            }
            self.show_welcome = open;
            if submit {
                if let Some(server) = &self.current_server {
                    let answers: Vec<OnboardingAnswer> = questions
                        .iter()
                        .map(|q| OnboardingAnswer {
                            question_id: q.id,
                            option_id: self.onboarding_answers[&q.id],
                        })
                        .collect();
                    self.net.send(Command::CompleteOnboarding {
                        server_id: server.id,
                        request: CompleteOnboardingRequest { answers },
                    });
                }
            }
        }

        // Create an onboarding question. Each option pairs a label with the
        // role it grants; only roles without management or moderation
        // permissions may be picked.
        let roles_for_editor = self.roles.clone();
        let mut save_clicked = false;
        let mut editor_open = false;
        if let Some(editor) = self.onboarding_editor.as_mut() {
            let grantable: Vec<Role> = roles_for_editor
                .iter()
                .filter(|r| !r.managed && !role_is_privileged(r.permissions))
                .cloned()
                .collect();
            let mut open = true;
            let mut remove_idx: Option<usize> = None;
            let mut add_option = false;
            let chosen = Dialog::new(&mut open, "New question")
                .action("Save", ())
                .cancel("Cancel")
                .show_with(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_width(300.0);
                        ui.add(
                            TextField::new(&mut editor.prompt, "Question")
                                .hint("Which game do you play?"),
                        );
                    });
                    ui.add_space(8.0);
                    ui.label(RichText::new("OPTIONS").small().weak());
                    ui.add_space(2.0);
                    for j in 0..editor.options.len() {
                        // The label field wants the whole row, so the role
                        // menu gets its own row: side by side, the field's
                        // infinite desired width would squeeze the menu to
                        // zero and make it unclickable.
                        ui.horizontal(|ui| {
                            ui.set_width(300.0);
                            ui.add(
                                TextField::new(&mut editor.options[j].label, "Option")
                                    .hint("Valorant"),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.set_width(300.0);
                            // The remove button goes first so the menu gets
                            // the space that is left of it.
                            if ui
                                .add(IconButton::new(icon::DELETE, "Remove option"))
                                .clicked()
                            {
                                remove_idx = Some(j);
                            }
                            let mut select = Select::new(&mut editor.options[j].role_id, "Role");
                            for role in &grantable {
                                select = select.option(Some(role.id), role.name.clone());
                            }
                            ui.add(select);
                        });
                        ui.add_space(4.0);
                    }
                    ui.add_space(4.0);
                    if ui.add(Button::text("Add option")).clicked() {
                        add_option = true;
                    }
                });
            editor_open = open;
            save_clicked = chosen.is_some();
            if add_option {
                editor.options.push(OptionEditor {
                    label: String::new(),
                    role_id: None,
                });
            }
            if let Some(j) = remove_idx {
                if j < editor.options.len() {
                    editor.options.remove(j);
                }
            }
        }
        if save_clicked {
            if let Some(server) = &self.current_server {
                // The Save button was clicked: take the half-finished editor,
                // validate it and send the request.
                if let Some(editor) = self.onboarding_editor.take() {
                    let prompt = editor.prompt.trim().to_string();
                    let options: Vec<CreateOnboardingOptionRequest> = editor
                        .options
                        .iter()
                        .filter(|o| !o.label.trim().is_empty() && o.role_id.is_some())
                        .map(|o| CreateOnboardingOptionRequest {
                            label: o.label.trim().to_string(),
                            role_id: o.role_id.unwrap_or_default(),
                        })
                        .collect();
                    if prompt.is_empty() || options.is_empty() {
                        self.toasts
                            .add(Toast::new("Enter a question and at least one option."));
                    } else {
                        self.net.send(Command::CreateOnboardingQuestion {
                            server_id: server.id,
                            request: CreateOnboardingQuestionRequest { prompt, options },
                        });
                    }
                }
            }
        } else if !editor_open {
            // Closed with Cancel or the X: drop the half-finished editor.
            self.onboarding_editor = None;
        }

        // Delete an onboarding question. Deleting removes it for everyone, so
        // it asks first.
        if let Some(question_id) = self.confirm_delete_question {
            let prompt = self
                .onboarding
                .as_ref()
                .and_then(|s| s.questions.iter().find(|q| q.id == question_id))
                .map(|q| q.prompt.clone())
                .unwrap_or_else(|| "this question".to_string());
            let mut open = true;
            let confirmed = Dialog::new(&mut open, "Delete question")
                .message(format!(
                    "Delete \"{prompt}\"? It will disappear from every member's onboarding."
                ))
                .destructive("Delete question", ())
                .cancel("Keep")
                .show(ui)
                .is_some();
            if confirmed {
                self.confirm_delete_question = None;
                if let Some(server) = &self.current_server {
                    self.net.send(Command::DeleteOnboardingQuestion {
                        server_id: server.id,
                        question_id,
                    });
                }
            } else if !open {
                self.confirm_delete_question = None;
            }
        }

        // Toasts float above everything.
        self.toasts.show(ui);
    }
}

// ---------------------------------------------------------------------------
// small drawing helpers
// ---------------------------------------------------------------------------

/// Whether a role carries management or moderation permissions, and so may
/// not be granted by onboarding. Mirrors the server's `is_privileged` so the
/// question dialog only offers roles the server would accept.
fn role_is_privileged(permissions: Permissions) -> bool {
    const PRIVILEGED: u64 = Permissions::ADMINISTRATOR.bits()
        | Permissions::MANAGE_SERVER.bits()
        | Permissions::MANAGE_ROLES.bits()
        | Permissions::KICK_MEMBERS.bits()
        | Permissions::BAN_MEMBERS.bits()
        | Permissions::TIMEOUT_MEMBERS.bits()
        | Permissions::MANAGE_EVENTS.bits()
        | Permissions::MANAGE_WEBHOOKS.bits()
        | Permissions::MANAGE_AUTOMOD.bits();
    (permissions.bits() & PRIVILEGED) != 0
}

/// A round server button with the server's initials. Returns true when clicked.
fn server_circle(ui: &mut Ui, server: &Server, selected: bool) -> bool {
    let label = initials(&server.name);
    let response = glass::rail(ui, |ui| {
        ui.add(if selected {
            Button::filled(label).min_width(46.0)
        } else {
            Button::tonal(label).min_width(46.0)
        })
    });
    glass::shine(ui, response.rect, 23.0);

    // Selected indicator bar on the left.
    if selected {
        ui.painter().rect_filled(
            egui::Rect::from_center_size(
                egui::pos2(response.rect.left() - 5.0, response.rect.center().y),
                Vec2::new(4.0, 24.0),
            ),
            2.0,
            Color32::WHITE,
        );
    }
    response.on_hover_text(&server.name).clicked()
}

/// The heading of a group in the channel sidebar. Added first in a horizontal
/// layout, so it is level with the button after it.
fn sidebar_header(ui: &mut Ui, text: &str) {
    ui.set_min_height(32.0);
    ui.label(
        RichText::new(text)
            .small()
            .strong()
            .color(GLASS_COLORS.on_surface_muted),
    );
}

/// A clickable row across the sidebar. Returns true when clicked.
fn sidebar_row(ui: &mut Ui, title: String, selected: bool) -> bool {
    glass::row(ui, selected, |ui| {
        ListSection::new().show(ui, |ui| ui.add(ListRow::new(title)).clicked())
    })
}

/// A clickable direct-message row across the sidebar (ticket #48). Returns
/// true when clicked.
fn dm_row(ui: &mut Ui, title: &str, selected: bool) -> bool {
    sidebar_row(ui, title.to_string(), selected)
}

/// A clickable channel row. Returns true when clicked.
fn channel_row(ui: &mut Ui, channel: &Channel, selected: bool) -> bool {
    // The marker tells the kinds apart at a glance.
    let title = format!("{}  {}", channel_marker(channel.kind), channel.name);
    sidebar_row(ui, title, selected)
}

/// The sign shown before a channel's name, telling the kinds apart.
fn channel_marker(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Text => "#",
        ChannelKind::Voice => "\u{266a}",
        ChannelKind::Announcement => "\u{1f4e2}",
        ChannelKind::Forum => "\u{1f4ac}",
        ChannelKind::Stage => "\u{1f3a4}",
    }
}

/// The text of an event's start notice, naming the server it is in. The name
/// is left out in the rare case the server list has not loaded yet, so the
/// notice is never lost.
fn event_start_notice(servers: &[Server], server_id: Uuid, event_name: &str) -> String {
    match servers.iter().find(|s| s.id == server_id) {
        Some(server) => format!("“{event_name}” is starting now in {}", server.name),
        None => format!("“{event_name}” is starting now"),
    }
}

/// Order forum posts for the list (ticket #59). Latest activity puts the post
/// with the newest reply, or the newest post, first. Newest orders by
/// creation time alone.
fn sort_posts(posts: &mut [ForumPost], sort: PostSort) {
    match sort {
        PostSort::LatestActivity => {
            posts.sort_by_key(|p| std::cmp::Reverse((p.last_activity_at, p.message_id)));
        }
        PostSort::Newest => {
            posts.sort_by_key(|p| std::cmp::Reverse((p.created_at, p.message_id)));
        }
    }
}

/// The tags of a forum post, as small chips (ticket #60).
fn tag_chips(ui: &mut Ui, tags: &[ForumTag]) {
    if tags.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for tag in tags {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new(&tag.name).small());
            });
        }
    });
}

/// Who wrote a forum post, and when.
fn post_byline(post: &ForumPost) -> String {
    format!(
        "{} \u{00b7} {}",
        post.author_name,
        format_local_time(post.created_at)
    )
}

/// What the user asked the role screen to do, collected during drawing and
/// applied afterwards so the UI never borrows `self` twice.
enum RoleAction {
    Create,
    Edit(Uuid),
    Save,
    Cancel,
    AskDelete(Uuid),
    MoveUp(Uuid),
    MoveDown(Uuid),
    Assign {
        user_id: Uuid,
        role_id: Uuid,
        add: bool,
    },
}

/// What the user asked the Activities screen to do, collected during drawing
/// and applied afterwards so the UI never borrows `self` twice.
enum ActivityAction {
    /// Start (or join) an Activity in the current channel.
    Start(Activity),
}

/// What the user asked the events screen to do, collected during drawing and
/// applied afterwards so the UI never borrows `self` twice.
enum EventAction {
    Create,
    Edit(Uuid),
    Save,
    AskDelete(Uuid),
    /// Mark or unmark the caller's interest in an event.
    ToggleInterest(Uuid, bool),
}

/// What the user asked the onboarding screen to do, collected during drawing
/// and applied afterwards so the UI never borrows `self` twice.
enum OnboardingAction {
    /// Open the dialog for a new question.
    CreateQuestion,
    /// Ask before deleting a question.
    AskDeleteQuestion(Uuid),
    /// Answer every question and receive the chosen roles.
    Complete(Vec<OnboardingAnswer>),
}

/// The buttons on one row of the role list.
struct RoleRowResponse {
    edit: bool,
    up: bool,
    down: bool,
    delete: bool,
}

/// A row in the role list: the role's name and position, plus edit, reorder
/// and delete buttons. Roles the caller may not manage are drawn dimmed with
/// their buttons disabled.
fn role_row(
    ui: &mut Ui,
    list_width: f32,
    role: &Role,
    selected: bool,
    editable: bool,
    can_up: bool,
    can_down: bool,
) -> RoleRowResponse {
    let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
    let mut out = RoleRowResponse {
        edit: false,
        up: false,
        down: false,
        delete: false,
    };

    let frame = egui::Frame::default()
        .fill(if selected {
            colors.control
        } else {
            Color32::TRANSPARENT
        })
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 4));
    frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            // The name gets the list's width minus the frame's horizontal
            // margins (6 px each side) and the button strip, derived from the
            // fixed list width rather than this row's available width, so a
            // long name truncates and the buttons stay inside the panel.
            let strip = 104.0_f32;
            let name_width = (list_width - 12.0 - strip).max(40.0);

            let name = if role.managed {
                format!("@{}", role.name.trim_start_matches('@'))
            } else {
                role.name.clone()
            };
            let mut text = RichText::new(name);
            if !editable {
                text = text.weak();
            }
            let label = ui
                .scope(|ui| {
                    ui.set_width(name_width);
                    ui.add(egui::Label::new(text).truncate())
                })
                .inner;
            if label.clicked() && editable {
                out.edit = true;
            }
            // The icon set has no up/down arrows, so reorder uses text.
            let up = ui.add_enabled(
                can_up,
                egui::Button::new(RichText::new("\u{25B2}").size(10.0))
                    .min_size(Vec2::new(24.0, 20.0)),
            );
            if up.on_hover_text("Move this role up").clicked() && can_up {
                out.up = true;
            }
            let down = ui.add_enabled(
                can_down,
                egui::Button::new(RichText::new("\u{25BC}").size(10.0))
                    .min_size(Vec2::new(24.0, 20.0)),
            );
            if down.on_hover_text("Move this role down").clicked() && can_down {
                out.down = true;
            }
            let delete = ui
                .add_enabled(
                    editable && !role.managed,
                    IconButton::new(icon::DELETE, "Delete role"),
                )
                .on_hover_text(if role.managed {
                    "The @everyone role cannot be deleted"
                } else {
                    "Delete this role"
                });
            if delete.clicked() {
                out.delete = true;
            }
        });
    });
    out
}

/// Order roles the way the list is shown: the managed `@everyone` role last,
/// the others highest position first, ties broken by name so the order is
/// stable. The server orders its reorder the same way.
fn sort_roles(mut roles: Vec<Role>) -> Vec<Role> {
    roles.sort_by(|a, b| {
        a.managed
            .cmp(&b.managed)
            .then_with(|| b.position.cmp(&a.position))
            .then_with(|| a.name.cmp(&b.name))
    });
    roles
}

/// Up to two uppercase initials from a name.
fn initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace() {
        if let Some(c) = word.chars().next() {
            out.extend(c.to_uppercase());
            if out.len() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// The optional reason field of the moderation dialogs.
fn reason_field(ui: &mut Ui, reason: &mut String) {
    ui.add(TextField::new(reason, "Reason").hint("optional, shown in the audit log"));
}

/// The reason as sent to the server: none when the field was left blank.
fn typed_reason(reason: &str) -> Option<String> {
    Some(reason.trim().to_string()).filter(|r| !r.is_empty())
}

/// The whole minutes the timeout dialog's Minutes field holds, from 1 to
/// [`MAX_TIMEOUT_MINUTES`]. The error names the allowed range.
fn parse_timeout_minutes(text: &str) -> Result<i64, String> {
    match text.trim().parse::<i64>() {
        Ok(minutes) if (1..=MAX_TIMEOUT_MINUTES).contains(&minutes) => Ok(minutes),
        _ => Err(format!(
            "Enter whole minutes from 1 to {MAX_TIMEOUT_MINUTES} (28 days)."
        )),
    }
}

/// Format a duration in seconds the way the timeout dialog shows it.
fn format_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    let rest = secs % 60;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if rest > 0 || parts.is_empty() {
        parts.push(format!("{rest}s"));
    }
    parts.join(" ")
}

/// The current time as Unix milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A timeout end time that is still in the future, or `None` when it has
/// already passed: a `timeout_until` in the past counts as no timeout.
fn active_timeout(until: i64) -> Option<i64> {
    (until > now_ms()).then_some(until)
}

/// Whether two Unix-millisecond timestamps fall on the same local calendar
/// day.
fn same_local_day(a: i64, b: i64) -> bool {
    use chrono::{Local, TimeZone};
    let day = |ms: i64| {
        Local
            .timestamp_millis_opt(ms)
            .single()
            .map(|dt| dt.format("%Y-%m-%d").to_string())
    };
    match (day(a), day(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Format a Unix-millisecond timestamp as local HH:MM.
fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => dt.format("%H:%M").to_string(),
        _ => String::new(),
    }
}

/// Format a byte count as a short, human-readable size, e.g. "1.4 MB".
fn format_size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let bytes = bytes.max(0) as f64;
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Format a Unix-millisecond timestamp as a local date and time, e.g.
/// "Sat 27 Dec 2026, 20:30". This is what lets each member see an event's
/// start in their own time zone.
fn format_local_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => dt.format("%a %d %b %Y, %H:%M").to_string(),
        _ => String::new(),
    }
}

/// Parse a local `YYYY-MM-DD` date and `HH:MM` time into Unix milliseconds.
/// Returns `None` when either field is missing or malformed, so the caller can
/// ask for a valid start time instead of guessing.
fn parse_local_time(date: &str, time: &str) -> Option<i64> {
    use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
    let time = NaiveTime::parse_from_str(time.trim(), "%H:%M").ok()?;
    let naive = NaiveDateTime::new(date, time);
    // Interpret the wall-clock time in the member's local zone.
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp_millis())
}

/// The server channel a search hit lives in, with its server (ticket #62:
/// a forum post counts as its channel). `None` for a DM.
fn search_place_channel(place: &SearchPlace) -> Option<(Uuid, Uuid)> {
    match place {
        SearchPlace::Channel {
            server_id,
            channel_id,
            ..
        }
        | SearchPlace::Post {
            server_id,
            channel_id,
            ..
        } => Some((*server_id, *channel_id)),
        SearchPlace::Dm { .. } => None,
    }
}

/// The excerpt a reply quotes, matching the server's truncation: at most 100
/// characters, on a char boundary, marked with an ellipsis.
fn quote_excerpt(text: &str) -> String {
    const LIMIT: usize = 100;
    if text.chars().count() <= LIMIT {
        return text.to_string();
    }
    let mut cut = text
        .char_indices()
        .nth(LIMIT)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text[..cut].to_string();
    out.push('…');
    out
}

/// True on the frame the Enter key is pressed.
fn ctx_input_enter(ui: &Ui) -> bool {
    ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
}

/// Resolve an Activity URL against the server's base URL. The built-in
/// example activity is served by the server at a relative path, so it is
/// resolved here; a registered Activity may already have an absolute URL.
fn resolve_activity_url(base_url: &str, url: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        format!("{}{}", base_url.trim_end_matches('/'), url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn past_timeout_counts_as_no_timeout() {
        assert_eq!(active_timeout(now_ms() - 1_000), None);
    }

    #[test]
    fn future_timeout_is_kept() {
        let until = now_ms() + 60_000;
        assert_eq!(active_timeout(until), Some(until));
    }

    #[test]
    fn same_local_day_compares_calendar_days() {
        let now = now_ms();
        assert!(same_local_day(now, now));
        // More than 24 hours ahead is always a different local day.
        assert!(!same_local_day(now, now + 25 * 3_600 * 1_000));
    }

    #[test]
    fn timeout_minutes_accept_whole_minutes_in_range() {
        assert_eq!(parse_timeout_minutes("45"), Ok(45));
        assert_eq!(parse_timeout_minutes(" 1 "), Ok(1));
        assert_eq!(parse_timeout_minutes("40320"), Ok(40_320));
    }

    #[test]
    fn timeout_minutes_refuse_empty_zero_non_numeric_and_too_long() {
        for text in [
            "",
            "   ",
            "0",
            "-5",
            "40321",
            "1.5",
            "ten",
            "99999999999999999999",
        ] {
            assert!(parse_timeout_minutes(text).is_err(), "accepted {text:?}");
        }
        let message = parse_timeout_minutes("0").unwrap_err();
        assert!(message.contains("1 to 40320"), "{message}");
    }
}
