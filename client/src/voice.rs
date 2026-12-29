//! Voice channels: connects to the media server (the self-hosted LiveKit
//! backend, chosen by the server's configuration) and keeps the state the UI
//! shows: who is connected, who is speaking, and the local mute/deafen flags.
//!
//! The LiveKit room runs on a background Tokio task. The UI thread only sends
//! [`VoiceCommand`]s and reads the shared [`VoiceState`], so it never blocks
//! on the network or on audio.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::StreamExt;
use livekit::prelude::*;
use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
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
/// The most samples one participant's mixing queue holds before the oldest
/// are dropped: about a second at 48 kHz stereo.
const MAX_QUEUE_SAMPLES: usize = 48_000 * 2;
/// The receive volume range the UI offers: 0 is silence, 1 is the level the
/// speaker sent, 2 is twice as loud.
pub const VOLUME_MIN: f32 = 0.0;
pub const VOLUME_MAX: f32 = 2.0;
pub const VOLUME_DEFAULT: f32 = 1.0;

/// What the UI shows for one participant in a voice channel.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceParticipant {
    /// Stable identity of the participant; the key the volume is stored under.
    pub identity: String,
    pub name: String,
    pub speaking: bool,
    /// True when the participant's microphone is muted on the server side.
    pub muted: bool,
    pub is_self: bool,
    /// This listener's receive volume for the participant, 0 to [`VOLUME_MAX`].
    pub volume: f32,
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

/// Commands from the UI to the voice task.
pub enum VoiceCommand {
    /// Connect to a voice channel with a token the server issued after
    /// checking join permission.
    Join {
        url: String,
        token: String,
        display_name: String,
        channel_id: uuid::Uuid,
    },
    Leave,
    SetMuted(bool),
    SetDeafened(bool),
    /// Set how loudly this listener hears one participant. The volume is
    /// stored per participant and survives rejoining and restarting.
    SetVolume {
        identity: String,
        volume: f32,
    },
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

    pub fn join(&self, url: String, token: String, display_name: String, channel_id: uuid::Uuid) {
        let _ = self.tx.send(VoiceCommand::Join {
            url,
            token,
            display_name,
            channel_id,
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

    /// Set how loudly this listener hears one participant.
    pub fn set_volume(&self, identity: String, volume: f32) {
        // Update the snapshot right away so the slider reflects the change on
        // the next frame instead of waiting for the voice task to rebuild the
        // participant list.
        {
            let mut s = self.state.lock().unwrap();
            if let Some(p) = s.participants.iter_mut().find(|p| p.identity == identity) {
                p.volume = volume;
            }
        }
        let _ = self.tx.send(VoiceCommand::SetVolume { identity, volume });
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
    /// Per-participant receive volumes, keyed by participant identity.
    volumes: HashMap<String, f32>,
    /// The receive mixer: taps every remote audio track, applies each
    /// participant's volume and plays the mix through the output device.
    mixer: Mixer,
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
    // Per-participant receive volumes, loaded once so they survive restarts.
    let mut volumes = crate::config::VoiceVolumes::load().volumes;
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
                    } => {
                        {
                            let mut s = state.lock().unwrap();
                            s.status = VoiceStatus::Connecting;
                            s.error = None;
                        }
                        ctx.request_repaint();
                        match connect(&url, &token, &display_name, &volumes).await {
                            Ok(sess) => {
                                // Tap every remote audio track that is
                                // already subscribed; later ones arrive as
                                // TrackSubscribed events.
                                for p in sess.room.remote_participants().values() {
                                    for pub_ in p.track_publications().values() {
                                        if let Some(RemoteTrack::Audio(at)) = pub_.track() {
                                            sess.mixer.tap(p.identity().clone(), at);
                                        }
                                    }
                                }
                                session = Some(sess);
                                {
                                    let mut s = state.lock().unwrap();
                                    s.status = VoiceStatus::Connected;
                                    s.channel_id = Some(channel_id);
                                    s.muted = muted;
                                    s.deafened = deafened;
                                }
                                ctx.request_repaint();
                                // Re-apply the user's flags to the fresh room.
                                if let Some(sess) = session.as_mut() {
                                    apply_mute(sess, muted, *ptt_rx.borrow());
                                    apply_deafen(&sess.room, deafened);
                                    refresh_participants(sess, &state);
                                    ctx.request_repaint();
                                }
                            }
                            Err(err) => {
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.participants.clear();
                                s.error = Some(format!("Could not connect: {err}"));
                            }
                        }
                        ctx.request_repaint();
                    }
                    VoiceCommand::Leave => {}
                    VoiceCommand::SetMuted(m) => muted = m,
                    VoiceCommand::SetDeafened(d) => deafened = d,
                    VoiceCommand::SetVolume { identity, volume } => {
                        let volume = volume.clamp(VOLUME_MIN, VOLUME_MAX);
                        volumes.insert(identity, volume);
                        crate::config::VoiceVolumes {
                            volumes: volumes.clone(),
                        }
                        .save();
                    }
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
                            | RoomEvent::TrackPublished { .. }
                            | RoomEvent::ActiveSpeakersChanged { .. } => {
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                            }
                            // A track that just became subscribed must be
                            // disabled right away when deafened: before
                            // subscription `set_enabled` is a no-op. It is
                            // also tapped into the receive mixer so its
                            // volume can be controlled.
                            RoomEvent::TrackSubscribed {
                                track, participant, ..
                            } => {
                                if let RemoteTrack::Audio(at) = track {
                                    let identity = participant.identity().clone();
                                    sess.mixer.tap(identity, at);
                                }
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                                // A track published while deafened must start
                                // disabled.
                                apply_deafen(&sess.room, deafened);
                            }
                            // A track that went away must leave the mixer,
                            // or its queue would keep playing stale audio.
                            RoomEvent::TrackUnsubscribed { track, .. } => {
                                if let RemoteTrack::Audio(at) = track {
                                    sess.mixer.untap(at.sid().as_str());
                                }
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                            }
                            RoomEvent::TrackUnpublished { publication, .. } => {
                                sess.mixer.untap(publication.sid().as_str());
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                            }
                            RoomEvent::ParticipantDisconnected(p) => {
                                let identity = p.identity().to_string();
                                sess.mixer.untap_identity(&identity);
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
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
                            VoiceCommand::SetVolume { identity, volume } => {
                                let volume = volume.clamp(VOLUME_MIN, VOLUME_MAX);
                                volumes.insert(identity.clone(), volume);
                                crate::config::VoiceVolumes {
                                    volumes: volumes.clone(),
                                }
                                .save();
                                sess.volumes.insert(identity, volume);
                                sess.mixer.set_volume(&sess.volumes);
                                // Keep the participant list in sync so the
                                // slider shows the new value even if a room
                                // event rebuilt it in the meantime.
                                refresh_participants(sess, &state);
                            }
                            VoiceCommand::Join { .. } => {
                                // Already in a channel; joining another one
                                // leaves first.
                                let _ = sess.room.close().await;
                                session = None;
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

/// Connects to the media server and publishes the microphone.
///
/// The display name travels in the token's `name` claim, which the media
/// server applies at join; no metadata update is needed (and the token does
/// not grant one).
///
/// `volumes` are the per-participant receive volumes restored from the last
/// session; they seed the receive mixer so a rejoin keeps the user's choices.
async fn connect(
    url: &str,
    token: &str,
    _display_name: &str,
    volumes: &HashMap<String, f32>,
) -> Result<Session, String> {
    let audio = PlatformAudio::new().map_err(|e| format!("audio device: {e}"))?;
    let mic = LocalAudioTrack::create_audio_track("mic", audio.rtc_source());

    let mut options = RoomOptions::default();
    // The media server only detects active speakers on tracks marked as a
    // microphone; without the source nobody is ever shown as speaking.
    let publish = TrackPublishOptions {
        source: TrackSource::Microphone,
        ..Default::default()
    };
    options.publish_tracks = vec![(LocalTrack::Audio(mic), publish)];

    let (room, events) = Room::connect(url, token, options)
        .await
        .map_err(|e| format!("{e}"))?;

    // Take over playout so each participant's volume can be controlled. If no
    // output device is available, fall back to the platform playout: voice
    // still works, just without per-user volume.
    let mixer = match Mixer::new(volumes) {
        Ok(mixer) => mixer,
        Err(e) => {
            tracing::warn!(%e, "receive mixer unavailable; per-user volume disabled");
            // A previous session's mixer may have disabled the platform
            // playout; make sure it is on again so audio is still heard.
            LkRuntime::instance()
                .pc_factory()
                .set_adm_playout_enabled(true);
            Mixer::disabled()
        }
    };

    Ok(Session {
        room,
        events,
        _audio: audio,
        level_poll: tokio::time::interval(LEVEL_POLL),
        last_loud: HashMap::new(),
        volumes: volumes.clone(),
        mixer,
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
        identity: local.identity().to_string(),
        name: local.name(),
        speaking: !local_muted && (local.is_speaking() || loud(local.identity())),
        muted: local_muted,
        is_self: true,
        // The local user's own voice is not attenuated for themselves.
        volume: VOLUME_DEFAULT,
    });

    for remote in sess.room.remote_participants().values() {
        let muted = remote
            .track_publications()
            .values()
            .any(|p| p.kind() == TrackKind::Audio && p.is_muted());
        let identity = remote.identity().to_string();
        let volume = sess
            .volumes
            .get(&identity)
            .copied()
            .unwrap_or(VOLUME_DEFAULT);
        participants.push(VoiceParticipant {
            identity,
            name: remote.name(),
            speaking: !muted && (remote.is_speaking() || loud(remote.identity())),
            muted,
            is_self: false,
            volume,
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

// ===========================================================================
// Receive mixer: per-participant volume
// ===========================================================================
//
// LiveKit 0.15 has no per-track receive volume, so per-user volume is done by
// taking over playout: every remote audio track is tapped with a
// [`NativeAudioStream`], each participant's samples are scaled by their gain,
// and the mix is played through the default output device. The platform ADM's
// playout is disabled while the mixer is active so audio is not heard twice.

/// State shared between the per-track reader tasks and the output callback.
struct MixerState {
    /// Raw samples per track (interleaved f32), keyed by track SID.
    queues: HashMap<String, VecDeque<f32>>,
    /// Track SID -> participant identity.
    owners: HashMap<String, String>,
    /// Participant identity -> receive gain.
    gains: HashMap<String, f32>,
}

/// `NativeAudioStream` is not automatically `Send` (it holds a cxx `SharedPtr`
/// to a C++ sink), but it is built for cross-thread use: the WebRTC audio
/// thread pushes frames into a lock-free ring buffer and the consumer reads
/// from it. This wrapper lets the reader task run on the Tokio pool, mirroring
/// how livekit's own audio-filter plugin moves the stream across threads.
struct SendAudioStream(NativeAudioStream);
// SAFETY: see the comment on `SendAudioStream`.
unsafe impl Send for SendAudioStream {}

/// Takes over remote-audio playout so each participant's volume can be set.
struct Mixer {
    /// Shared with the reader tasks and the output callback.
    state: Arc<Mutex<MixerState>>,
    /// Kept alive so the output stream is not dropped while mixing.
    _output: Option<cpal::Stream>,
    /// Per-track reader tasks, keyed by track SID.
    tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    /// Sample rate and channel count of the output device. Tapped tracks are
    /// resampled to match, so the callback needs no resampling.
    sample_rate: i32,
    num_channels: i32,
    /// False when no output device was available: the mixer is inert and the
    /// platform ADM keeps playing audio (voice works, without per-user volume).
    enabled: bool,
}

impl Mixer {
    /// Opens the default output device and takes over playout.
    fn new(volumes: &HashMap<String, f32>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no audio output device".to_string())?;
        let config = device
            .default_output_config()
            .map_err(|e| format!("output config: {e}"))?;

        // Only float output is mixed; any other format falls back to the
        // platform playout (voice still works, just without per-user volume).
        if config.sample_format() != cpal::SampleFormat::F32 {
            return Err(format!(
                "unsupported output format {:?}",
                config.sample_format()
            ));
        }

        let stream_config = config.config();
        let sample_rate = stream_config.sample_rate as i32;
        let num_channels = stream_config.channels as i32;

        let state = Arc::new(Mutex::new(MixerState {
            queues: HashMap::new(),
            owners: HashMap::new(),
            gains: volumes.clone(),
        }));

        let mixer_state = Arc::clone(&state);
        let stream = device
            .build_output_stream(
                stream_config,
                move |data: &mut [f32], _info| {
                    mix_into(data, &mixer_state);
                },
                |err| tracing::warn!(%err, "voice output error"),
                None,
            )
            .map_err(|e| format!("output stream: {e}"))?;
        stream.play().map_err(|e| format!("output play: {e}"))?;

        // The platform ADM must stop playing remote audio, or it would be
        // heard on top of the mix.
        LkRuntime::instance()
            .pc_factory()
            .set_adm_playout_enabled(false);

        Ok(Self {
            state,
            _output: Some(stream),
            tasks: Mutex::new(HashMap::new()),
            sample_rate,
            num_channels,
            enabled: true,
        })
    }

    /// An inert mixer used when no output device is available.
    fn disabled() -> Self {
        Self {
            state: Arc::new(Mutex::new(MixerState {
                queues: HashMap::new(),
                owners: HashMap::new(),
                gains: HashMap::new(),
            })),
            _output: None,
            tasks: Mutex::new(HashMap::new()),
            sample_rate: 48_000,
            num_channels: 2,
            enabled: false,
        }
    }

    /// Starts tapping a remote participant's audio track.
    fn tap(&self, identity: ParticipantIdentity, track: RemoteAudioTrack) {
        if !self.enabled {
            return;
        }
        let sid = track.sid().to_string();
        // Already tapped (e.g. tapped at join and the TrackSubscribed event
        // also fired): do nothing.
        if self.tasks.lock().unwrap().contains_key(&sid) {
            return;
        }
        let identity_str = identity.to_string();

        // Record the owner so the callback can look up the gain.
        {
            let mut state = self.state.lock().unwrap();
            state.owners.insert(sid.clone(), identity_str);
            state.queues.entry(sid.clone()).or_default();
        }

        let rtc_track = track.rtc_track();
        let stream = SendAudioStream(NativeAudioStream::new(
            rtc_track,
            self.sample_rate,
            self.num_channels,
        ));
        let mixer_state = Arc::clone(&self.state);
        let task_sid = sid.clone();
        let handle = tokio::spawn(async move {
            read_track(stream, task_sid, mixer_state).await;
        });
        self.tasks.lock().unwrap().insert(sid, handle);
    }

    /// Stops tapping the track with the given SID.
    fn untap(&self, sid: &str) {
        {
            let mut state = self.state.lock().unwrap();
            state.queues.remove(sid);
            state.owners.remove(sid);
        }
        if let Some(handle) = self.tasks.lock().unwrap().remove(sid) {
            handle.abort();
        }
    }

    /// Stops tapping every track owned by the given participant.
    fn untap_identity(&self, identity: &str) {
        let sids: Vec<String> = {
            let state = self.state.lock().unwrap();
            state
                .owners
                .iter()
                .filter(|(_, id)| id.as_str() == identity)
                .map(|(sid, _)| sid.clone())
                .collect()
        };
        for sid in sids {
            self.untap(&sid);
        }
    }

    /// Updates the per-participant gains.
    fn set_volume(&self, volumes: &HashMap<String, f32>) {
        let mut state = self.state.lock().unwrap();
        state.gains = volumes.clone();
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        // Stop the reader tasks; dropping each NativeAudioStream removes its
        // sink from the track.
        for handle in self.tasks.lock().unwrap().values() {
            handle.abort();
        }
    }
}

/// Reads frames from one tapped track and pushes them into the shared queue.
async fn read_track(stream: SendAudioStream, sid: String, state: Arc<Mutex<MixerState>>) {
    let mut stream = stream.0;
    while let Some(frame) = stream.next().await {
        // The native sink already resampled to the output format, so the
        // samples are interleaved i16 at the device's rate and channels.
        let samples: Vec<f32> = frame.data.iter().map(|&s| s as f32 / 32768.0).collect();
        let mut st = state.lock().unwrap();
        let queue = st.queues.entry(sid.clone()).or_default();
        queue.extend(samples);
        // Cap the queue so a stalled callback cannot grow latency without
        // bound.
        while queue.len() > MAX_QUEUE_SAMPLES {
            queue.pop_front();
        }
    }
    // The track ended: drop its queue.
    let mut st = state.lock().unwrap();
    st.queues.remove(&sid);
}

/// The output callback: mixes every tapped track into `data`, applying each
/// participant's gain.
fn mix_into(data: &mut [f32], state: &Arc<Mutex<MixerState>>) {
    let mut st = state.lock().unwrap();
    // Start from silence so a track that runs dry does not repeat old samples.
    for sample in data.iter_mut() {
        *sample = 0.0;
    }
    // Snapshot the track SIDs first: reading each track's gain borrows the
    // guard, and holding a mutable borrow of the queues at the same time is
    // not allowed.
    let sids: Vec<String> = st.queues.keys().cloned().collect();
    for sid in sids {
        let gain = match st.owners.get(&sid) {
            Some(id) => st.gains.get(id).copied().unwrap_or(VOLUME_DEFAULT),
            None => VOLUME_DEFAULT,
        };
        if gain == 0.0 {
            // Turned down to silence: skip the track entirely.
            continue;
        }
        if let Some(queue) = st.queues.get_mut(&sid) {
            for out in data.iter_mut() {
                match queue.pop_front() {
                    Some(sample) => *out += sample * gain,
                    // This track has no more samples for this buffer.
                    None => break,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a mixer state with one queue per track: `(sid, owner, samples)`.
    fn state_with(
        tracks: &[(&str, &str, Vec<f32>)],
        gains: &[(&str, f32)],
    ) -> Arc<Mutex<MixerState>> {
        let mut queues = HashMap::new();
        let mut owners = HashMap::new();
        for (sid, owner, samples) in tracks {
            owners.insert(sid.to_string(), owner.to_string());
            queues.insert(sid.to_string(), samples.iter().copied().collect());
        }
        let gains = gains.iter().map(|(id, g)| (id.to_string(), *g)).collect();
        Arc::new(Mutex::new(MixerState {
            queues,
            owners,
            gains,
        }))
    }

    #[test]
    fn mix_scales_each_track_by_its_own_gain() {
        // Two participants: alice at 50%, bob at 200%. Each track contributes
        // one sample per output slot, so both slots hear alice + bob.
        let state = state_with(
            &[
                ("sid-a", "alice", vec![1.0, 1.0]),
                ("sid-b", "bob", vec![1.0, 1.0]),
            ],
            &[("alice", 0.5), ("bob", 2.0)],
        );
        let mut out = [0.0f32; 2];
        mix_into(&mut out, &state);
        assert!((out[0] - 2.5).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] - 2.5).abs() < 1e-6, "got {}", out[1]);
    }

    #[test]
    fn mix_silences_a_track_turned_down_to_zero() {
        // Alice is turned down to silence: only bob's track is heard.
        let state = state_with(
            &[
                ("sid-a", "alice", vec![1.0, 1.0]),
                ("sid-b", "bob", vec![1.0, 1.0]),
            ],
            &[("alice", 0.0), ("bob", 1.0)],
        );
        let mut out = [0.0f32; 2];
        mix_into(&mut out, &state);
        assert!((out[0] - 1.0).abs() < 1e-6, "got {}", out[0]);
        assert!((out[1] - 1.0).abs() < 1e-6, "got {}", out[1]);
    }

    #[test]
    fn mix_uses_default_gain_for_unknown_owner() {
        // A track whose participant has no stored volume plays at the default.
        let state = state_with(&[("sid-a", "alice", vec![0.25])], &[]);
        let mut out = [0.0f32; 1];
        mix_into(&mut out, &state);
        assert!((out[0] - 0.25).abs() < 1e-6, "got {}", out[0]);
    }

    #[test]
    fn mix_does_not_repeat_samples_when_a_track_runs_dry() {
        // One sample in the queue, two output slots: the second slot is
        // silence, not a repeat of the first sample.
        let state = state_with(&[("sid-a", "alice", vec![1.0])], &[]);
        let mut out = [0.0f32; 2];
        mix_into(&mut out, &state);
        assert!((out[0] - 1.0).abs() < 1e-6, "got {}", out[0]);
        assert_eq!(out[1], 0.0, "got {}", out[1]);
    }
}
