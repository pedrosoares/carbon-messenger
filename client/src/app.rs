//! The Carbonis desktop UI: an egui app built on the `carbonis-ui` widget
//! crate. Layout is Discord-like: server rail, channel list, message view and
//! member list, with a dark theme and our own branding.

use std::sync::Arc;

use carbonis_protocol::{
    invite_code_from_input, Channel, Invite, Member, Message, Server, ServerDetail, ServerEvent,
    User, INVITE_LINK_PREFIX,
};
use carbonis_ui::{
    icon, scroll_area, Button, Card, Dialog, IconButton, Material, TextField, Toast, Toasts,
};
use egui::{Align, Align2, Color32, FontId, Layout, RichText, Sense, Ui, Vec2};
use uuid::Uuid;

use crate::config::Session;
use crate::net::{self, Command, Event, NetHandle};

/// Carbonis brand accent (teal), applied over the Material dark scheme.
const BRAND: Color32 = Color32::from_rgb(0x00, 0xC9, 0xA7);
const BRAND_ON: Color32 = Color32::from_rgb(0x00, 0x38, 0x2C);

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

pub struct App {
    // networking
    net: NetHandle,
    evt_rx: tokio::sync::mpsc::UnboundedReceiver<Event>,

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
    current_channel: Option<Channel>,
    messages: Vec<Message>,
    has_more: bool,
    input: String,

    // dialogs
    show_add: bool,
    show_create_server: bool,
    create_server_name: String,
    show_join: bool,
    join_input: String,
    show_create_channel: bool,
    create_channel_name: String,
    show_invite: bool,
    invite: Option<Invite>,

    // status
    ws_connected: bool,
    toasts: Toasts<()>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, handle: tokio::runtime::Handle) -> Self {
        // Dark theme with our own brand colour.
        carbonis_ui::set_theme(
            &cc.egui_ctx,
            Arc::new(Material::new(true).with_primary(BRAND, BRAND_ON)),
        );

        let session = Session::load();
        let server_url = session.server_url.clone();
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
            current_channel: None,
            messages: Vec::new(),
            has_more: false,
            input: String::new(),
            show_add: false,
            show_create_server: false,
            create_server_name: String::new(),
            show_join: false,
            join_input: String::new(),
            show_create_channel: false,
            create_channel_name: String::new(),
            show_invite: false,
            invite: None,
            ws_connected: false,
            toasts: Toasts::default(),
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
            }
            Event::Live(event) => self.handle_live(event),
            Event::WsReady => self.ws_connected = true,
            Event::WsDisconnected => self.ws_connected = false,
            Event::InviteCreated(invite) => {
                self.invite = Some(invite);
                self.show_invite = true;
            }
            Event::LoggedOut => {
                self.reset_to_auth();
            }
        }
    }

    fn handle_live(&mut self, event: ServerEvent) {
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
                }
            }
            // Role changes are enforced server-side; the member list above
            // already reflects them through MemberRolesUpdated.
            ServerEvent::RoleCreated { .. }
            | ServerEvent::RoleUpdated { .. }
            | ServerEvent::RoleDeleted { .. } => {}
            ServerEvent::MessageDeleted { .. } | ServerEvent::Ready => {}
        }
    }

    fn apply_server_detail(&mut self, detail: ServerDetail) {
        self.current_server = Some(detail.server.clone());
        self.channels = detail.channels;
        self.members = detail.members;
        self.messages.clear();
        self.has_more = false;
        // Auto-open the first channel.
        if let Some(first) = self.channels.first().cloned() {
            self.select_channel(first);
        } else {
            self.current_channel = None;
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
    }

    fn select_channel(&mut self, channel: Channel) {
        self.current_channel = Some(channel.clone());
        self.messages.clear();
        self.has_more = false;
        if let Some(server) = &self.current_server {
            self.net.send(Command::SelectChannel {
                server_id: server.id,
                channel_id: channel.id,
            });
        }
    }

    fn reset_to_auth(&mut self) {
        self.user = None;
        self.screen = Screen::Auth;
        // Drop the stored session so a restart after sign-out shows a clean
        // sign-in screen instead of restoring the now-deleted token.
        self.session.clear_token();
        self.session.save();
        self.servers.clear();
        self.current_server = None;
        self.channels.clear();
        self.members.clear();
        self.current_channel = None;
        self.messages.clear();
        self.input.clear();
        self.ws_connected = false;
        self.password.clear();
    }

    fn send_message(&mut self) {
        let content = self.input.trim().to_string();
        if content.is_empty() {
            return;
        }
        if let (Some(server), Some(channel)) = (&self.current_server, &self.current_channel) {
            self.net.send(Command::SendMessage {
                server_id: server.id,
                channel_id: channel.id,
                content,
            });
            self.input.clear();
        }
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
        // Panels are added outermost-first; the central panel goes last.
        // Server rail (leftmost)
        egui::Panel::left("rail")
            .exact_size(64.0)
            .resizable(false)
            .show(ui, |ui| self.ui_rail(ui));

        // Channel list (inside the rail)
        egui::Panel::left("channels")
            .exact_size(220.0)
            .resizable(false)
            .show(ui, |ui| self.ui_channels(ui));

        // Member list (right edge)
        egui::Panel::right("members")
            .exact_size(200.0)
            .resizable(false)
            .show(ui, |ui| self.ui_members(ui));

        // Message view (fills the rest, shown last)
        egui::CentralPanel::default().show(ui, |ui| {
            self.ui_messages(ui);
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
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    if ui
                        .add(IconButton::new(icon::ADD, "Add or join a server"))
                        .clicked()
                    {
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
            .show(ui, |ui| {
                ui.separator();
                self.ui_user_panel(ui);
            });

        ui.vertical(|ui| {
            let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
            // Server header
            if let Some(server) = &self.current_server {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&server.name).heading().size(18.0));
                });
                ui.add_space(2.0);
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
                        Color32::from_rgb(0xF2, 0xB8, 0xB5)
                    }),
                );
                ui.add_space(8.0);
            }
            ui.separator();

            // Channels header with a create button
            ui.horizontal(|ui| {
                ui.label(RichText::new("TEXT CHANNELS").small().weak());
                let add = ui.add(IconButton::new(icon::ADD, "Create channel"));
                if add.clicked() {
                    self.show_create_channel = true;
                }
            });

            let channels = self.channels.clone();
            let current = self.current_channel.as_ref().map(|c| c.id);
            for channel in &channels {
                let selected = Some(channel.id) == current;
                if channel_row(ui, channel, selected) {
                    self.select_channel(channel.clone());
                }
            }

            if self.channels.is_empty() && self.current_server.is_some() {
                ui.label(RichText::new("No channels yet.").small().weak());
            }
        });
    }

    fn ui_user_panel(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(user) = &self.user {
                avatar_circle(ui, &user.username, 28.0, BRAND, BRAND_ON);
                ui.label(RichText::new(&user.username).strong());
            }
            // Push the sign-out button to the right edge.
            ui.add_space((ui.available_width() - 40.0).max(0.0));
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
        let members = self.members.clone();
        for member in &members {
            ui.horizontal(|ui| {
                avatar_circle(
                    ui,
                    &member.username,
                    24.0,
                    colors_surface(ui),
                    Color32::WHITE,
                );
                ui.label(&member.username);
            });
            ui.add_space(4.0);
        }
    }

    fn ui_messages(&mut self, ui: &mut Ui) {
        // Header
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if let Some(channel) = &self.current_channel {
                ui.label(
                    RichText::new(format!("# {}", channel.name))
                        .heading()
                        .size(18.0),
                );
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
            } else {
                ui.label(RichText::new("Carbonis").heading().size(18.0));
            }
        });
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

        // The input bar is pinned to the bottom of the message area. Adding it
        // as a bottom panel reserves that space up front; the message list
        // below fills whatever is left. (A plain `allocate_ui` would shrink to
        // the content, which collapses while the channel is empty.)
        egui::Panel::bottom("message_input")
            .exact_size(64.0)
            .show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    // The Send button is added first so it keeps its width; the
                    // field asks for every pixel that is left and fills the rest.
                    let send_clicked = ui.add(Button::filled("Send").min_width(72.0)).clicked();
                    let field = TextField::new(&mut self.input, "").hint(format!(
                        "Message #{}",
                        self.current_channel
                            .as_ref()
                            .map(|c| c.name.as_str())
                            .unwrap_or("")
                    ));
                    let response = ui.add(field);
                    let enter = ctx_input_enter(ui);
                    if (response.has_focus() && enter) || send_clicked {
                        self.send_message();
                    }
                });
            });

        // Message list fills the space above the input bar.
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
                self.ui_message(ui, message, me);
            }
        });
    }

    fn ui_message(&self, ui: &mut Ui, message: &Message, me: Option<Uuid>) {
        let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
        ui.horizontal_top(|ui| {
            avatar_circle(
                ui,
                &message.author_name,
                32.0,
                if message.author_id == me.unwrap_or_default() {
                    BRAND
                } else {
                    colors.surface
                },
                if message.author_id == me.unwrap_or_default() {
                    BRAND_ON
                } else {
                    colors.on_surface
                },
            );
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&message.author_name).strong());
                    ui.label(
                        RichText::new(format_time(message.created_at))
                            .small()
                            .weak(),
                    );
                });
                // Plain text only: user content is never interpreted as markup
                // or script.
                ui.add(egui::Label::new(RichText::new(&message.content)).wrap());
            });
        });
        ui.add_space(8.0);
    }

    // -- dialogs ----------------------------------------------------------

    fn ui_dialogs(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();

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

        // Create a channel.
        let mut channel = self.show_create_channel;
        let chosen = Dialog::new(&mut channel, "Create a channel")
            .action("Create", ())
            .cancel("Cancel")
            .show_with(ui, |ui| {
                ui.add(
                    TextField::new(&mut self.create_channel_name, "Channel name")
                        .hint("game-strategy"),
                );
            });
        self.show_create_channel = channel;
        if chosen.is_some() {
            let name = std::mem::take(&mut self.create_channel_name);
            if !name.trim().is_empty() {
                if let Some(server) = &self.current_server {
                    self.net.send(Command::CreateChannel {
                        server_id: server.id,
                        name,
                    });
                }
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

        // Toasts float above everything.
        self.toasts.show(ui);
    }
}

// ---------------------------------------------------------------------------
// small drawing helpers
// ---------------------------------------------------------------------------

fn colors_surface(ui: &Ui) -> Color32 {
    carbonis_ui::current_theme(ui.ctx()).tokens().colors.surface
}

/// A round server button with the server's initials. Returns true when clicked.
fn server_circle(ui: &mut Ui, server: &Server, selected: bool) -> bool {
    let size = 40.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;

    // Selected indicator bar on the left.
    if selected {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() - 12.0, rect.center().y - 10.0),
                Vec2::new(4.0, 20.0),
            ),
            2.0,
            BRAND,
        );
    }

    let fill = if selected { BRAND } else { colors.control };
    let text_color = if selected {
        BRAND_ON
    } else {
        colors.on_surface
    };
    ui.painter().circle_filled(rect.center(), size / 2.0, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials(&server.name),
        FontId::new(14.0, egui::FontFamily::Proportional),
        text_color,
    );
    response.on_hover_text(&server.name).clicked()
}

/// A round avatar with initials.
fn avatar_circle(ui: &mut Ui, name: &str, size: f32, fill: Color32, text: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter().circle_filled(rect.center(), size / 2.0, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials(name),
        FontId::new(size * 0.4, egui::FontFamily::Proportional),
        text,
    );
}

/// A clickable channel row. Returns true when clicked.
fn channel_row(ui: &mut Ui, channel: &Channel, selected: bool) -> bool {
    let colors = carbonis_ui::current_theme(ui.ctx()).tokens().colors;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::click());
    let fill = if selected {
        colors.control
    } else if response.hovered() {
        colors.surface
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 4.0, fill);
    }
    let text_color = if selected {
        colors.on_surface
    } else {
        colors.on_surface_muted
    };
    ui.painter().text(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("# {}", channel.name),
        FontId::new(15.0, egui::FontFamily::Proportional),
        text_color,
    );
    response.clicked()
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

/// Format a Unix-millisecond timestamp as local HH:MM.
fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(dt) => dt.format("%H:%M").to_string(),
        _ => String::new(),
    }
}

/// True on the frame the Enter key is pressed.
fn ctx_input_enter(ui: &Ui) -> bool {
    ui.ctx().input(|i| i.key_pressed(egui::Key::Enter))
}
