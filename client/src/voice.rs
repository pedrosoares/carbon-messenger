//! Voice channels: connects to the media server (the self-hosted LiveKit
//! backend, chosen by the server's configuration) and keeps the state the UI
//! shows: who is connected, who is speaking, and the local mute/deafen flags.
//!
//! The LiveKit room runs on a background Tokio task. The UI thread only sends
//! [`VoiceCommand`]s and reads the shared [`VoiceState`], so it never blocks
//! on the network or on audio.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use livekit::prelude::*;
use livekit::webrtc::stats::RtcStats;
use livekit::PlatformAudio;
use tokio::sync::{mpsc, watch};

/// How often the audio levels are read to decide who is speaking.
const LEVEL_POLL: Duration = Duration::from_millis(150);
/// Audio level (linear, 0 to 1) from which someone counts as speaking; about
/// -40 dBFS, above the noise of a quiet microphone.
const SPEAKING_LEVEL: f64 = 0.01;
/// The highlight stays this long after the last loud sample, so it does not
/// flicker between words.
const SPEAKING_HOLD: Duration = Duration::from_millis(500);

/// What the UI shows for one participant in a voice channel.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceParticipant {
    pub name: String,
    pub speaking: bool,
    /// True when the participant's microphone is muted on the server side.
    pub muted: bool,
    pub is_self: bool,
}

/// Connection state of the voice channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VoiceStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

/// The state the UI reads every frame.
#[derive(Clone, Debug, Default)]
pub struct VoiceState {
    pub status: VoiceStatus,
    /// The voice channel the user is in, if connected.
    pub channel_id: Option<uuid::Uuid>,
    pub muted: bool,
    pub deafened: bool,
    /// Everyone in the channel, the local user first.
    pub participants: Vec<VoiceParticipant>,
    /// The last error, shown to the user until the next successful join.
    pub error: Option<String>,
}

impl VoiceState {
    /// The panel state while a (re)join is in progress: the previous error is
    /// cleared, the old channel's participants are gone (a switch to another
    /// channel must not keep showing them), and the status shows the
    /// connection attempt.
    fn begin_join(&mut self) {
        self.status = VoiceStatus::Connecting;
        self.error = None;
        self.participants.clear();
    }

    /// The panel state after a successful (re)join: the new channel, with the
    /// user's mute and deafen choices kept across the switch (ticket #52).
    fn finish_join(&mut self, channel_id: uuid::Uuid, muted: bool, deafened: bool) {
        self.status = VoiceStatus::Connected;
        self.channel_id = Some(channel_id);
        self.muted = muted;
        self.deafened = deafened;
    }

    /// The panel state after a failed (re)join: disconnected, with the old
    /// channel and its participants gone and the error shown (ticket #52).
    fn fail_join(&mut self, err: String) {
        self.status = VoiceStatus::Disconnected;
        self.channel_id = None;
        self.participants.clear();
        self.error = Some(format!("Could not connect: {err}"));
    }
}

/// Commands from the UI to the voice task.
pub enum VoiceCommand {
    /// Connect to a voice channel with a token the server issued after
    /// checking join permission. `can_publish` comes from the server's token
    /// response: when false (a stage audience member) the microphone is not
    /// published at all, because the media server would reject the publish
    /// and fail the whole connection.
    Join {
        url: String,
        token: String,
        display_name: String,
        channel_id: uuid::Uuid,
        can_publish: bool,
    },
    Leave,
    SetMuted(bool),
    SetDeafened(bool),
}

/// The push-to-talk state, shared between the settings UI, the global-hotkey
/// listener and the voice task (ticket #26).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PttState {
    /// Push-to-talk mode is on: the microphone is only sent while the bound
    /// key is held.
    pub enabled: bool,
    /// The bound key is currently held down.
    pub pressed: bool,
}

/// The handle the settings UI and the global-hotkey listener hold. Cloning is
/// cheap; it is a sender for the shared [`PttState`].
#[derive(Clone)]
pub struct PttControl {
    tx: watch::Sender<PttState>,
}

impl PttControl {
    pub fn new() -> Self {
        Self {
            tx: watch::channel(PttState::default()).0,
        }
    }

    /// Turns push-to-talk mode on or off. Turning it off also releases the
    /// key, so the microphone cannot stay muted-open by a stuck press.
    pub fn set_enabled(&self, enabled: bool) {
        self.tx.send_modify(|s| {
            s.enabled = enabled;
            if !enabled {
                s.pressed = false;
            }
        });
    }

    /// Records that the bound key is held (or released).
    pub fn set_pressed(&self, pressed: bool) {
        self.tx.send_modify(|s| s.pressed = pressed);
    }

    /// A snapshot of the current state.
    pub fn state(&self) -> PttState {
        *self.tx.borrow()
    }

    /// A receiver for the voice task to follow changes.
    pub fn subscribe(&self) -> watch::Receiver<PttState> {
        self.tx.subscribe()
    }
}

impl Default for PttControl {
    fn default() -> Self {
        Self::new()
    }
}

/// The handle the UI holds. Cloning is cheap; the task lives for the app's
/// lifetime.
#[derive(Clone)]
pub struct VoiceManager {
    tx: mpsc::UnboundedSender<VoiceCommand>,
    state: Arc<Mutex<VoiceState>>,
}

impl VoiceManager {
    /// Starts the voice task on the given runtime handle.
    ///
    /// `ctx` is used to wake the UI whenever the voice state changes, so the
    /// panel updates without the user moving or clicking (as `net::spawn`
    /// does for chat events).
    pub fn spawn(handle: &tokio::runtime::Handle, ctx: egui::Context, ptt: PttControl) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(VoiceState::default()));
        let task_state = Arc::clone(&state);
        handle.spawn(async move { run(&mut rx, task_state, ctx, ptt).await });
        Self { tx, state }
    }

    /// A snapshot of the current voice state.
    pub fn state(&self) -> VoiceState {
        self.state.lock().unwrap().clone()
    }

    pub fn join(
        &self,
        url: String,
        token: String,
        display_name: String,
        channel_id: uuid::Uuid,
        can_publish: bool,
    ) {
        let _ = self.tx.send(VoiceCommand::Join {
            url,
            token,
            display_name,
            channel_id,
            can_publish,
        });
    }

    pub fn leave(&self) {
        let _ = self.tx.send(VoiceCommand::Leave);
    }

    pub fn set_muted(&self, muted: bool) {
        let _ = self.tx.send(VoiceCommand::SetMuted(muted));
    }

    pub fn set_deafened(&self, deafened: bool) {
        let _ = self.tx.send(VoiceCommand::SetDeafened(deafened));
    }
}

/// A live connection to one voice channel.
struct Session {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    /// Kept alive so the microphone stream is not dropped while connected.
    _audio: PlatformAudio,
    /// Ticks when the audio levels are due to be read.
    level_poll: tokio::time::Interval,
    /// When each participant's audio was last above [`SPEAKING_LEVEL`].
    last_loud: HashMap<ParticipantIdentity, Instant>,
}

/// Connect to the media server with a freshly issued token and wire the new
/// session into the shared state.
///
/// Shared by the first join and a rejoin: when a member's role in a stage
/// channel changes (invited on stage, or moved back to the audience), the UI
/// asks for a new token and rejoins, so the media server enforces the new
/// publish permission. Re-applying the mute/deafen flags keeps the user's
/// choice across the reconnect.
///
/// `connect` is the step that reaches the media server with the fresh token.
/// It is a parameter so the rejoin logic (ticket #52: a join while connected
/// must connect to the new channel, not be thrown away) can be tested without
/// a media server; production passes [`connect`]. The credentials are owned
/// strings so the future does not borrow them, which keeps the bound
/// higher-ranked over the caller's lifetimes.
#[allow(clippy::too_many_arguments)]
async fn do_join<C, Fut>(
    session: &mut Option<Session>,
    muted: bool,
    deafened: bool,
    ptt: PttState,
    can_publish: bool,
    state: &Arc<Mutex<VoiceState>>,
    ctx: &egui::Context,
    url: String,
    token: String,
    display_name: String,
    channel_id: uuid::Uuid,
    connect: C,
) where
    C: FnOnce(String, String, String, bool) -> Fut,
    Fut: std::future::Future<Output = Result<Session, String>>,
{
    {
        let mut s = state.lock().unwrap();
        s.begin_join();
    }
    ctx.request_repaint();
    match connect(url, token, display_name, can_publish).await {
        Ok(sess) => {
            *session = Some(sess);
            {
                let mut s = state.lock().unwrap();
                s.finish_join(channel_id, muted, deafened);
            }
            ctx.request_repaint();
            // Re-apply the user's flags to the fresh room.
            if let Some(sess) = session.as_mut() {
                apply_mute(sess, muted, ptt);
                apply_deafen(&sess.room, deafened);
                refresh_participants(sess, state);
                ctx.request_repaint();
            }
        }
        Err(err) => {
            let mut s = state.lock().unwrap();
            s.fail_join(err);
        }
    }
    ctx.request_repaint();
}

async fn run(
    rx: &mut mpsc::UnboundedReceiver<VoiceCommand>,
    state: Arc<Mutex<VoiceState>>,
    ctx: egui::Context,
    ptt: PttControl,
) {
    let mut session: Option<Session> = None;
    // Mute/deafen flags survive a reconnect so the user's choice is kept.
    let mut muted = false;
    let mut deafened = false;
    // Push-to-talk changes arrive on their own channel; the microphone follows
    // them while connected.
    let mut ptt_rx = ptt.subscribe();

    loop {
        match session.as_mut() {
            // Not connected: wait for a join command.
            None => {
                let cmd = match rx.recv().await {
                    Some(cmd) => cmd,
                    None => break,
                };
                match cmd {
                    VoiceCommand::Join {
                        url,
                        token,
                        display_name,
                        channel_id,
                        can_publish,
                    } => {
                        // Copy the PTT state out first: the borrow guard must
                        // not live across the await below.
                        let ptt = *ptt_rx.borrow();
                        do_join(
                            &mut session,
                            muted,
                            deafened,
                            ptt,
                            can_publish,
                            &state,
                            &ctx,
                            url,
                            token,
                            display_name,
                            channel_id,
                            connect,
                        )
                        .await;
                    }
                    VoiceCommand::Leave => {}
                    VoiceCommand::SetMuted(m) => muted = m,
                    VoiceCommand::SetDeafened(d) => deafened = d,
                }
            }

            // Connected: react to room events and UI commands.
            Some(sess) => {
                tokio::select! {
                    evt = sess.events.recv() => {
                        let Some(evt) = evt else { break };
                        tracing::debug!(?evt, "voice room event");
                        match evt {
                            RoomEvent::ParticipantConnected(_)
                            | RoomEvent::ParticipantDisconnected(_)
                            | RoomEvent::TrackPublished { .. }
                            | RoomEvent::TrackUnpublished { .. }
                            // A track that just became subscribed must be
                            // disabled right away when deafened: before
                            // subscription `set_enabled` is a no-op.
                            | RoomEvent::TrackSubscribed { .. }
                            | RoomEvent::ActiveSpeakersChanged { .. } => {
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                                // A track published while deafened must start
                                // disabled.
                                apply_deafen(&sess.room, deafened);
                            }
                            RoomEvent::Disconnected { .. } => {
                                // The server dropped us; the room is final.
                                let _ = sess.room.close().await;
                                session = None;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.participants.clear();
                            }
                            _ => {}
                        }
                        ctx.request_repaint();
                    }
                    _ = sess.level_poll.tick() => {
                        measure_levels(sess).await;
                        if refresh_participants(sess, &state) {
                            ctx.request_repaint();
                        }
                    }
                    // Push-to-talk: the microphone follows the held key.
                    _ = ptt_rx.changed() => {
                        let ptt = *ptt_rx.borrow_and_update();
                        apply_mute(sess, muted, ptt);
                        ctx.request_repaint();
                    }
                    cmd = rx.recv() => {
                        let Some(cmd) = cmd else { break };
                        match cmd {
                            VoiceCommand::Leave => {
                                let _ = sess.room.close().await;
                                session = None;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.participants.clear();
                            }
                            VoiceCommand::SetMuted(m) => {
                                muted = m;
                                apply_mute(sess, m, *ptt_rx.borrow());
                                state.lock().unwrap().muted = m;
                            }
                            VoiceCommand::SetDeafened(d) => {
                                deafened = d;
                                apply_deafen(&sess.room, d);
                                state.lock().unwrap().deafened = d;
                            }
                            VoiceCommand::Join {
                                url,
                                token,
                                display_name,
                                channel_id,
                                can_publish,
                            } => {
                                // Rejoin: switching to another voice channel
                                // with one click (ticket #52), or moving
                                // between speaker and audience in a stage
                                // channel. Leave the old room, then connect
                                // with the fresh token the server just issued,
                                // so the media server enforces the new publish
                                // permission. The join is not thrown away: one
                                // click moves the user to the new channel.
                                let _ = sess.room.close().await;
                                session = None;
                                // Copy the PTT state out first: the borrow
                                // guard must not live across the await below.
                                let ptt = *ptt_rx.borrow();
                                do_join(
                                    &mut session,
                                    muted,
                                    deafened,
                                    ptt,
                                    can_publish,
                                    &state,
                                    &ctx,
                                    url,
                                    token,
                                    display_name,
                                    channel_id,
                                    connect,
                                )
                                .await;
                            }
                        }
                        ctx.request_repaint();
                    }
                }
            }
        }
    }

    // The UI is gone: leave the channel and stop the microphone.
    if let Some(sess) = session.as_mut() {
        let _ = sess.room.close().await;
    }
}

/// Connects to the media server, publishing the microphone only when the
/// token allows it.
///
/// The display name travels in the token's `name` claim, which the media
/// server applies at join; no metadata update is needed (and the token does
/// not grant one).
///
/// `can_publish` is the server's verdict on whether this member may send
/// audio (ticket #11): a stage audience member holds a listen-only token,
/// and publishing the microphone with it would make the media server reject
/// the publish and fail the entire connection. Such members connect without
/// publishing anything and simply listen.
async fn connect(
    url: String,
    token: String,
    _display_name: String,
    can_publish: bool,
) -> Result<Session, String> {
    let audio = PlatformAudio::new().map_err(|e| format!("audio device: {e}"))?;

    let mut options = RoomOptions::default();
    if can_publish {
        let mic = LocalAudioTrack::create_audio_track("mic", audio.rtc_source());
        // The media server only detects active speakers on tracks marked as a
        // microphone; without the source nobody is ever shown as speaking.
        let publish = TrackPublishOptions {
            source: TrackSource::Microphone,
            ..Default::default()
        };
        options.publish_tracks = vec![(LocalTrack::Audio(mic), publish)];
    }

    let (room, events) = Room::connect(&url, &token, options)
        .await
        .map_err(|e| format!("{e}"))?;

    Ok(Session {
        room,
        events,
        _audio: audio,
        level_poll: tokio::time::interval(LEVEL_POLL),
        last_loud: HashMap::new(),
    })
}

/// Applies the effective local mute to the microphone track.
///
/// The microphone is muted when the user muted manually, or when push-to-talk
/// is on and the bound key is not held (ticket #26).
fn apply_mute(sess: &mut Session, manual_muted: bool, ptt: PttState) {
    let mute = manual_muted || (ptt.enabled && !ptt.pressed);
    let local = sess.room.local_participant();
    for publication in local.track_publications().values() {
        if publication.kind() == TrackKind::Audio {
            if mute {
                publication.mute();
            } else {
                publication.unmute();
            }
        }
    }
}

/// Deafens or undeafens: disables or enables every remote audio track.
fn apply_deafen(room: &Room, deafened: bool) {
    for participant in room.remote_participants().values() {
        for publication in participant.track_publications().values() {
            if publication.kind() == TrackKind::Audio {
                publication.set_enabled(!deafened);
            }
        }
    }
}

/// Notes who is loud right now, from the media engine's own audio levels: the
/// captured microphone for the local user, the received audio for the others.
/// The media server's active-speaker events alone are not enough, as they
/// depend on an RTP header extension this client's audio does not carry.
async fn measure_levels(sess: &mut Session) {
    let now = Instant::now();

    let local = sess.room.local_participant();
    for publication in local.track_publications().values() {
        let Some(track) = publication.track() else {
            continue;
        };
        if publication.kind() == TrackKind::Audio {
            let stats = track.get_stats().await.unwrap_or_default();
            let level = stats.iter().find_map(|stat| match stat {
                RtcStats::MediaSource(source) => Some(source.audio.audio_level),
                _ => None,
            });
            tracing::debug!(?level, "local mic level");
            if level.is_some_and(|l| l >= SPEAKING_LEVEL) {
                sess.last_loud.insert(local.identity(), now);
            }
        }
    }

    for remote in sess.room.remote_participants().values() {
        for publication in remote.track_publications().values() {
            let Some(track) = publication.track() else {
                continue;
            };
            if publication.kind() == TrackKind::Audio {
                let stats = track.get_stats().await.unwrap_or_default();
                let level = stats.iter().find_map(|stat| match stat {
                    RtcStats::InboundRtp(inbound) => Some(inbound.inbound.audio_level),
                    _ => None,
                });
                tracing::debug!(
                    remote = %remote.name(),
                    enabled = publication.is_enabled(),
                    ?level,
                    "received audio level"
                );
                if is_loud(&stats) {
                    sess.last_loud.insert(remote.identity(), now);
                }
            }
        }
    }
}

/// Whether one audio track's statistics show someone speaking.
fn is_loud(stats: &[RtcStats]) -> bool {
    stats.iter().any(|stat| {
        let level = match stat {
            // What the microphone captures.
            RtcStats::MediaSource(source) => source.audio.audio_level,
            // What is received from someone else.
            RtcStats::InboundRtp(inbound) => inbound.inbound.audio_level,
            _ => 0.0,
        };
        level >= SPEAKING_LEVEL
    })
}

/// Rebuilds the participant list the UI shows. Returns whether it changed.
fn refresh_participants(sess: &Session, state: &Arc<Mutex<VoiceState>>) -> bool {
    let mut participants = Vec::new();
    let loud = |identity: ParticipantIdentity| {
        sess.last_loud
            .get(&identity)
            .is_some_and(|at| at.elapsed() < SPEAKING_HOLD)
    };

    let local = sess.room.local_participant();
    let local_muted = local
        .track_publications()
        .values()
        .any(|p| p.kind() == TrackKind::Audio && p.is_muted());
    participants.push(VoiceParticipant {
        name: local.name(),
        speaking: !local_muted && (local.is_speaking() || loud(local.identity())),
        muted: local_muted,
        is_self: true,
    });

    for remote in sess.room.remote_participants().values() {
        let muted = remote
            .track_publications()
            .values()
            .any(|p| p.kind() == TrackKind::Audio && p.is_muted());
        participants.push(VoiceParticipant {
            name: remote.name(),
            speaking: !muted && (remote.is_speaking() || loud(remote.identity())),
            muted,
            is_self: false,
        });
    }

    let mut state = state.lock().unwrap();
    let changed = state.participants != participants;
    if changed {
        tracing::debug!(
            local_speaking = local.is_speaking(),
            participants = ?participants.iter().map(|p| (p.name.clone(), p.speaking)).collect::<Vec<_>>(),
            "voice participants changed"
        );
    }
    state.participants = participants;
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(name: &str) -> VoiceParticipant {
        VoiceParticipant {
            name: name.to_string(),
            speaking: false,
            muted: false,
            is_self: false,
        }
    }

    /// Regression test for ticket #52: a join while already connected must
    /// connect to the new channel with that command's url and token — the old
    /// code threw the join away, so a second click was needed. When the new
    /// connection fails, the user ends up disconnected: the old channel and
    /// its participants are gone from the panel and the error is shown.
    #[tokio::test]
    async fn rejoin_uses_the_new_channel_and_resets_state_on_failure() {
        let old_channel = uuid::Uuid::new_v4();
        let new_channel = uuid::Uuid::new_v4();
        let state = Arc::new(Mutex::new(VoiceState {
            status: VoiceStatus::Connected,
            channel_id: Some(old_channel),
            participants: vec![remote("someone in the old channel")],
            ..Default::default()
        }));
        let ctx = egui::Context::default();
        let mut session = None;
        let mut attempted: Option<(String, String)> = None;
        do_join(
            &mut session,
            false,
            false,
            PttState::default(),
            true,
            &state,
            &ctx,
            "wss://new.example".to_string(),
            "token-for-the-new-channel".to_string(),
            "me".to_string(),
            new_channel,
            |url, token, _display_name, _can_publish| {
                attempted = Some((url, token));
                // The old channel's state is reset before the new connection
                // is attempted: no stale participants, no stale error.
                let s = state.lock().unwrap();
                assert_eq!(s.status, VoiceStatus::Connecting);
                assert!(s.participants.is_empty());
                assert!(s.error.is_none());
                std::future::ready(Err("media server refused".to_string()))
            },
        )
        .await;

        // The join was not thrown away: the new channel's credentials were used.
        assert_eq!(
            attempted,
            Some((
                "wss://new.example".to_string(),
                "token-for-the-new-channel".to_string()
            ))
        );
        // The failed rejoin leaves the user disconnected, with the old channel
        // gone and the error shown.
        let s = state.lock().unwrap();
        assert_eq!(s.status, VoiceStatus::Disconnected);
        assert_eq!(s.channel_id, None);
        assert!(s.participants.is_empty());
        assert!(s.error.as_deref().unwrap().contains("media server refused"));
    }

    /// A successful rejoin shows the new channel and keeps the mute and
    /// deafen choices made in the old one (ticket #52).
    #[test]
    fn rejoin_shows_the_new_channel_and_keeps_mute_and_deafen() {
        let old_channel = uuid::Uuid::new_v4();
        let new_channel = uuid::Uuid::new_v4();
        let mut state = VoiceState {
            status: VoiceStatus::Connected,
            channel_id: Some(old_channel),
            muted: true,
            deafened: true,
            participants: vec![remote("someone in the old channel")],
            ..Default::default()
        };
        state.finish_join(new_channel, true, true);
        assert_eq!(state.status, VoiceStatus::Connected);
        assert_eq!(state.channel_id, Some(new_channel));
        assert!(state.muted);
        assert!(state.deafened);
    }
}
