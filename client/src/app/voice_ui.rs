//! The voice parts of the main screen, laid out like Discord's: the people in
//! each voice channel under its name, the "Voice Connected" panel and the
//! microphone and headphone buttons at the bottom of the sidebar, and the
//! settings page.

use std::time::{Duration, Instant};

use carbonis_protocol::VoiceMember;
use carbonis_ui::Switch;
use egui::{Popup, PopupCloseBehavior, SetOpenCommand};

use super::*;
use crate::glass::Tool;
use crate::icons;

/// How often the list of people in the voice channels is refreshed while the
/// main screen is shown.
const MEMBERS_REFRESH: Duration = Duration::from_secs(3);
/// The ring around someone who is speaking, and the "Voice Connected" text.
const LIVE_GREEN: Color32 = Color32::from_rgb(0x1E, 0x84, 0x49);

/// One person under a voice channel.
#[derive(Clone, Debug, PartialEq)]
struct VoiceRow {
    /// Their media-server identity, which is their Carbonis user id.
    identity: String,
    name: String,
    is_self: bool,
    speaking: bool,
    muted: bool,
    camera: bool,
    streaming: bool,
    /// How loudly we hear them; `None` unless we are in a call with them.
    volume: Option<f32>,
}

/// The people to list under `channel_id`. The call we are in is live, with who
/// is speaking; for any other channel the server's last answer is all there is.
fn voice_rows(
    channel_id: Uuid,
    me: Option<Uuid>,
    state: &VoiceState,
    polled: &HashMap<Uuid, Vec<VoiceMember>>,
) -> Vec<VoiceRow> {
    if state.channel_id == Some(channel_id) {
        return state
            .participants
            .iter()
            .map(|p| VoiceRow {
                identity: p.identity.clone(),
                name: p.name.clone(),
                is_self: p.is_self,
                speaking: p.speaking,
                muted: p.muted,
                camera: if p.is_self {
                    state.camera_on
                } else {
                    state.videos.iter().any(|v| v.identity == p.identity)
                },
                streaming: p.streaming
                    || (p.is_self && state.sharing)
                    || state.screen_shares.iter().any(|s| s.identity == p.identity),
                volume: (!p.is_self).then_some(p.volume),
            })
            .collect();
    }
    polled
        .get(&channel_id)
        .into_iter()
        .flatten()
        // The server's answer lags behind us leaving. Unless we are in the
        // call from another device, our own entry is stale.
        .filter(|m| Some(m.user_id) != me)
        .map(|m| VoiceRow {
            identity: m.user_id.to_string(),
            name: m.username.clone(),
            is_self: false,
            speaking: false,
            muted: m.muted,
            camera: m.camera,
            streaming: m.streaming,
            volume: None,
        })
        .collect()
}

/// One server-settings page: whether the user may open it, its view, its label
/// and what opens it.
type SettingsTab = (bool, MainView, &'static str, fn(&mut App));

impl App {
    /// Ask who is in the voice channels, every few seconds and right away
    /// after opening another server or joining or leaving a call.
    pub(super) fn refresh_voice_members(&mut self, ctx: &egui::Context) {
        let Some(server_id) = self.current_server.as_ref().map(|s| s.id) else {
            return;
        };
        let key = (server_id, self.voice.state().channel_id);
        let due = match &self.voice_members_asked {
            Some((asked, at)) => *asked != key || at.elapsed() >= MEMBERS_REFRESH,
            None => true,
        };
        if due {
            self.voice_members_asked = Some((key, Instant::now()));
            self.net.send(Command::LoadVoiceMembers { server_id });
        }
        ctx.request_repaint_after(MEMBERS_REFRESH);
    }

    /// The people in one voice or stage channel, under its row.
    pub(super) fn ui_voice_members(&mut self, ui: &mut Ui, channel_id: Uuid) {
        let state = self.voice.state();
        let me = self.user.as_ref().map(|u| u.id);
        for mut row in voice_rows(channel_id, me, &state, &self.voice_members) {
            // The media server does not always know the name.
            if row.name.is_empty() {
                if let Ok(id) = Uuid::parse_str(&row.identity) {
                    row.name = self.member_name(id);
                }
            }
            let picture = match Uuid::parse_str(&row.identity) {
                Ok(id) => self.user_picture(ui.ctx(), id),
                Err(_) => None,
            };
            let response = glass::voice_member(
                ui,
                &row.name,
                &initials(&row.name),
                row.is_self,
                picture.as_ref(),
                row.speaking.then_some(LIVE_GREEN),
                &[
                    (row.camera, icons::VIDEOCAM, "camera on"),
                    (row.muted, icons::MIC_OFF, "muted"),
                ],
                row.streaming,
            );
            let Some(volume) = row.volume else { continue };
            // A click or a right click opens the options for that person.
            let toggled = response.clicked() || response.secondary_clicked();
            let response = response.on_hover_text("Click for volume and streams");
            Popup::from_response(&response)
                .open_memory(toggled.then_some(SetOpenCommand::Toggle))
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| {
                    ui.set_width(200.0);
                    glass::mini(ui, |ui| self.ui_voice_member_options(ui, &row, volume));
                });
        }
        if state.channel_id != Some(channel_id) {
            return;
        }
        // The stream being watched. Cameras are shown in the chat area.
        if state.watching.is_some() {
            self.ui_watched_stream(ui);
        } else {
            self.watch_texture = None;
        }
    }

    /// The popup of one person in our call: how loudly we hear them, and what
    /// they are streaming.
    fn ui_voice_member_options(&mut self, ui: &mut Ui, row: &VoiceRow, mut volume: f32) {
        ui.label(glass::name(&row.name, 14.0));
        let slider = Slider::new(&mut volume, VOLUME_MIN..=VOLUME_MAX, "Volume")
            .step(0.05)
            .format(|v| format!("{}%", (v * 100.0).round() as i32));
        if ui.add(slider).changed() {
            self.voice.set_volume(row.identity.clone(), volume);
        }
        if !row.streaming {
            return;
        }
        // In its own window (ticket #28), or small in the sidebar (ticket #29).
        let in_window = self.watching.contains(&row.identity);
        let label = if in_window {
            "Close stream window"
        } else {
            "Watch in a window"
        };
        if ui.add(Button::tonal(label).full_width()).clicked() {
            if in_window {
                self.watching.remove(&row.identity);
            } else {
                self.watching.insert(row.identity.clone());
            }
        }
        let in_sidebar = self.voice.state().watching.as_deref() == Some(row.identity.as_str());
        let label = if in_sidebar {
            "Stop watching"
        } else {
            "Watch in the sidebar"
        };
        if ui.add(Button::tonal(label).full_width()).clicked() {
            if in_sidebar {
                self.voice.stop_watching();
            } else {
                self.voice.watch(row.identity.clone());
            }
        }
    }

    /// Whether [`App::ui_voice_panel`] has anything to show.
    pub(super) fn has_voice_panel(&self) -> bool {
        let state = self.voice.state();
        state.channel_id.is_some()
            || state.status == VoiceStatus::Connecting
            || state.error.is_some()
            || self.my_timeout_until().is_some()
    }

    /// The panel above the user's name: the state of the call, leaving it, and
    /// the camera, screen and game buttons.
    pub(super) fn ui_voice_panel(&mut self, ui: &mut Ui) {
        let state = self.voice.state();
        let error = |ui: &mut Ui, text: &str| {
            ui.label(RichText::new(text).small().color(GLASS_COLORS.error));
        };
        self.ui_voice_timeout_notice(ui);
        if let Some(err) = &state.error {
            error(ui, err);
        }
        if state.channel_id.is_none() && state.status != VoiceStatus::Connecting {
            return;
        }
        let connected = state.status == VoiceStatus::Connected;

        ui.horizontal(|ui| {
            let (text, color) = if connected {
                ("Voice Connected", LIVE_GREEN)
            } else {
                ("Connecting…", GLASS_COLORS.on_surface_muted)
            };
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
            icons::SIGNAL.paint(ui.painter(), rect.center(), 18.0, color, true);
            ui.label(glass::name(text, 13.0).color(color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let leave = Tool::new(icons::CALL_END, "Disconnect").danger(true);
                if ui.add_enabled(connected, leave).clicked() {
                    self.voice.leave();
                }
            });
        });
        if let Some(place) = &self.voice_place {
            let place = format!("{} / {}", place.channel, place.server);
            ui.add(egui::Label::new(RichText::new(place).small().weak()).truncate());
        }
        if !connected {
            return;
        }

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let width = (ui.available_width() - 2.0 * 6.0) / 3.0;
            // Without the Video or Stream permission the buttons are disabled:
            // the media server would refuse the track anyway.
            let camera = if !state.can_publish_video {
                Tool::new(
                    icons::VIDEOCAM_OFF,
                    "Your role does not allow video in this channel",
                )
            } else if state.camera_on {
                Tool::new(icons::VIDEOCAM, "Turn camera off").active(true)
            } else {
                Tool::new(icons::VIDEOCAM, "Turn camera on")
            };
            if ui
                .add_enabled(state.can_publish_video, camera.wide(width))
                .clicked()
            {
                self.voice.set_camera(!state.camera_on);
            }

            let no_stream = "Your role does not allow streaming in this channel";
            let share = if state.sharing {
                Tool::new(icons::STOP_SCREEN_SHARE, "Stop sharing your screen").active(true)
            } else if state.can_stream {
                Tool::new(icons::SCREEN_SHARE, "Share your screen")
            } else {
                Tool::new(icons::SCREEN_SHARE, no_stream)
            };
            if ui
                .add_enabled(state.can_stream || state.sharing, share.wide(width))
                .clicked()
            {
                if state.sharing {
                    self.voice.stop_share();
                } else {
                    self.screen_picker = Some(screen::list_targets());
                }
            }

            let streaming = state.streaming.is_some();
            let game = if streaming {
                Tool::new(icons::GAME, "Stop streaming your game").active(true)
            } else if state.can_stream {
                Tool::new(icons::GAME, "Stream a game")
            } else {
                Tool::new(icons::GAME, no_stream)
            };
            if ui
                .add_enabled(state.can_stream || streaming, game.wide(width))
                .clicked()
            {
                if streaming {
                    self.voice.stop_stream();
                } else {
                    self.open_stream_dialog();
                }
            }
        });

        let note = |ui: &mut Ui, text: String| {
            ui.label(RichText::new(text).small().weak());
        };
        if let Some(info) = &state.streaming {
            note(ui, format!("Streaming {} at {} fps", info.title, info.fps));
            note(ui, stream::SHARE_AUDIO_NOTE.to_string());
        }
        if state.listen_only {
            note(ui, "Listen only: you cannot speak here.".into());
        } else if self.ptt.state().enabled {
            note(ui, format!("Push-to-talk: hold {}", self.ptt_key_label()));
        }
        for err in [&state.camera_error, &state.stream_error]
            .into_iter()
            .flatten()
        {
            error(ui, err);
        }
    }

    /// The microphone, headphone and settings buttons next to the user's name,
    /// from the right edge. They work before joining a channel too.
    pub(super) fn ui_voice_buttons(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.x = 2.0;
        let settings =
            Tool::new(icon::SETTINGS, "User settings").active(self.view == MainView::UserSettings);
        if ui.add(settings).clicked() {
            if self.view == MainView::UserSettings {
                self.back_to_chat();
            } else {
                self.view = MainView::UserSettings;
            }
        }
        let state = self.voice.state();
        let headset = if state.deafened {
            Tool::new(icons::HEADSET_OFF, "Undeafen").danger(true)
        } else {
            Tool::new(icons::HEADSET, "Deafen: stop hearing others")
        };
        if ui.add(headset).clicked() {
            self.voice.set_deafened(!state.deafened);
        }
        let mic = if state.listen_only {
            Tool::new(icons::MIC_OFF, "You cannot speak in this channel")
        } else if state.muted {
            Tool::new(icons::MIC_OFF, "Unmute").danger(true)
        } else {
            Tool::new(icons::MIC, "Mute: stop others hearing you")
        };
        if ui.add_enabled(!state.listen_only, mic).clicked() {
            self.voice.set_muted(!state.muted);
        }
    }

    fn ptt_key_label(&self) -> String {
        if self.session.voice_ptt_key.is_empty() {
            "(no key set)".to_string()
        } else {
            ptt::format_hotkey(&self.session.voice_ptt_key)
        }
    }

    /// The user's own settings: the account, and voice.
    pub(super) fn ui_user_settings(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("User Settings").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.separator();
        scroll_area(ui.ctx()).show(ui, |ui| {
            ui.set_max_width(560.0);
            ui.add_space(8.0);
            ui.label(RichText::new("My Account").heading().size(16.0));
            ui.add_space(6.0);
            if let Some(user) = self.user.clone() {
                let picture = self.user_picture(ui.ctx(), user.id);
                Card::new().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        glass::avatar(
                            ui,
                            &user.username,
                            &initials(&user.username),
                            44.0,
                            true,
                            picture.as_ref(),
                        );
                        ui.label(glass::name(&user.username, 16.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add(Button::tonal("Sign out").destructive()).clicked() {
                                self.net.send(Command::Logout);
                            }
                        });
                    });
                    // The profile picture (ticket #69): replaces the initials
                    // for everyone who can see the account.
                    ui.horizontal(|ui| {
                        if ui.add(Button::tonal("Change picture")).clicked() {
                            self.choose_avatar();
                        }
                        if user.avatar_url.is_some()
                            && ui.add(Button::text("Remove picture")).clicked()
                        {
                            self.net.send(Command::RemoveAvatar);
                        }
                    });
                });
            }
            ui.add_space(20.0);
            ui.label(RichText::new("Voice & Audio").heading().size(16.0));
            ui.add_space(6.0);
            Card::new().show(ui, |ui| self.ui_audio_settings(ui));
        });
    }

    /// Noise suppression, and push-to-talk with its key (ticket #26).
    fn ui_audio_settings(&mut self, ui: &mut Ui) {
        let mut suppress = self.session.noise_suppression;
        if ui
            .add(Switch::new(&mut suppress, "Noise suppression"))
            .changed()
        {
            self.voice.set_noise_suppression(suppress);
            self.session.noise_suppression = suppress;
            self.session.save();
        }
        ui.label(
            RichText::new("Reduces background noise on your microphone.")
                .small()
                .weak(),
        );
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);

        let mut enabled = self.session.voice_ptt_enabled;
        if ui.add(Switch::new(&mut enabled, "Push-to-talk")).changed() {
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
        ui.label(
            RichText::new("Your microphone is only sent while the key is held.")
                .small()
                .weak(),
        );
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("Key:");
            ui.label(RichText::new(self.ptt_key_label()).monospace());
            let label = if self.ptt_capturing {
                "Press a key… (Esc cancels)"
            } else {
                "Change key"
            };
            if ui.add(Button::tonal(label)).clicked() {
                self.ptt_capturing = true;
            }
            if !self.session.voice_ptt_key.is_empty() && ui.add(Button::text("Clear")).clicked() {
                self.session.voice_ptt_key.clear();
                self.session.save();
                if let Some(hotkeys) = self.ptt_hotkeys.as_mut() {
                    hotkeys.clear();
                }
            }
        });
        // Global hotkeys may not be available, for example under Wayland.
        if self.ptt_hotkeys.is_none() {
            let why = if ptt::is_wayland() {
                "This session runs under Wayland, which does not allow global hotkeys. "
            } else {
                "The system does not allow global hotkeys here. "
            };
            ui.label(
                RichText::new(format!(
                    "{why}Push-to-talk only works while the Carbon Messenger window is focused."
                ))
                .small()
                .weak(),
            );
        } else if let Some(err) = &self.ptt_error {
            ui.label(RichText::new(err).small().color(GLASS_COLORS.error));
        }
    }

    /// Open the first server-settings page the user may use. Onboarding is
    /// open to every member.
    pub(super) fn open_server_settings(&mut self) {
        if self.can_manage_server() || self.can_view_audit_log() {
            self.open_settings();
        } else if self.can_manage_roles() {
            self.open_roles();
        } else {
            self.open_onboarding();
        }
    }

    /// The heading of the server-settings pages, with a tab for each page the
    /// user may use, so none offers something the server would refuse.
    pub(super) fn ui_server_settings_tabs(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Server Settings").heading().size(18.0));
            ui.add_space(8.0);
            if ui.add(Button::text("Back to chat")).clicked() {
                self.back_to_chat();
            }
        });
        ui.horizontal_wrapped(|ui| {
            let general = self.can_manage_server() || self.can_view_audit_log();
            let tabs: [SettingsTab; 3] = [
                (general, MainView::Settings, "General", App::open_settings),
                (
                    self.can_manage_roles(),
                    MainView::Roles,
                    "Roles & Permissions",
                    App::open_roles,
                ),
                (
                    true,
                    MainView::Onboarding,
                    "Onboarding",
                    App::open_onboarding,
                ),
            ];
            for (allowed, view, label, open) in tabs {
                if !allowed {
                    continue;
                }
                let button = if self.view == view {
                    Button::filled(label)
                } else {
                    Button::text(label)
                };
                if ui.add(button).clicked() && self.view != view {
                    open(self);
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::VoiceParticipant;

    fn member(user_id: Uuid, name: &str) -> VoiceMember {
        VoiceMember {
            user_id,
            username: name.into(),
            muted: true,
            camera: false,
            streaming: false,
        }
    }

    #[test]
    fn the_call_we_are_in_is_live_and_others_come_from_the_server() {
        let (mine, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (me, bob) = (Uuid::from_u128(3), Uuid::from_u128(4));
        let state = VoiceState {
            channel_id: Some(mine),
            participants: vec![VoiceParticipant {
                identity: me.to_string(),
                name: "me".into(),
                speaking: true,
                muted: false,
                is_self: true,
                streaming: false,
                volume: 1.0,
            }],
            ..Default::default()
        };
        let polled = HashMap::from([
            (mine, vec![member(bob, "stale")]),
            (other, vec![member(bob, "bob"), member(me, "me")]),
        ]);

        let rows = voice_rows(mine, Some(me), &state, &polled);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].speaking && rows[0].is_self && rows[0].volume.is_none());

        // Our own stale entry in a channel we are not in is left out.
        let rows = voice_rows(other, Some(me), &state, &polled);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "bob");
        assert!(rows[0].muted);

        assert!(voice_rows(Uuid::from_u128(9), Some(me), &state, &polled).is_empty());
    }
}
