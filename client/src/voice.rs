//! Voice channels: connects to the media server (the self-hosted LiveKit
//! backend, chosen by the server's configuration) and keeps the state the UI
//! shows: who is connected, who is speaking, and the local mute/deafen flags.
//!
//! The LiveKit room runs on a background Tokio task. The UI thread only sends
//! [`VoiceCommand`]s and reads the shared [`VoiceState`], so it never blocks
//! on the network or on audio.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use livekit::options::{VideoCodec, VideoEncoding};
use livekit::prelude::*;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::stats::RtcStats;
use livekit::webrtc::video_source::RtcVideoSource;
use livekit::PlatformAudio;
use tokio::sync::{mpsc, watch};
use webrtc_sys::apm::ffi::create_apm;

use crate::stream::{self, CaptureHandle, FrameSlot};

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
    /// The participant's identity on the media server (their Carbonis user id).
    pub identity: String,
    pub name: String,
    pub speaking: bool,
    /// True when the participant's microphone is muted on the server side.
    pub muted: bool,
    pub is_self: bool,
    /// True while the participant shares a game or screen (ticket #29).
    pub streaming: bool,
}

/// What the local user is streaming (ticket #29).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    /// The title of the window being streamed.
    pub title: String,
    /// The frame rate the stream is sent at.
    pub fps: u32,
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
    /// Whether microphone noise suppression is currently applied.
    pub noise_suppression: bool,
    /// Everyone in the channel, the local user first.
    pub participants: Vec<VoiceParticipant>,
    /// The last error, shown to the user until the next successful join.
    pub error: Option<String>,
    /// Whether the token allows streaming in this channel (ticket #29).
    pub can_stream: bool,
    /// The stream the local user is sending, if any.
    pub streaming: Option<StreamInfo>,
    /// The identity of the participant whose stream is being watched, if any.
    pub watching: Option<String>,
    /// The last streaming error, shown until the next stream starts.
    pub stream_error: Option<String>,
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
        self.clear_streams();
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
        self.clear_streams();
    }

    /// Forgets the streaming state of the channel being left: nothing is
    /// streamed or watched once the room is gone (ticket #29).
    fn clear_streams(&mut self) {
        self.can_stream = false;
        self.streaming = None;
        self.watching = None;
        self.stream_error = None;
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
        /// Whether microphone noise suppression should be applied.
        noise_suppression: bool,
        can_publish: bool,
        /// Whether the server allows streaming a game in this channel.
        can_stream: bool,
    },
    Leave,
    /// Share the window with this id as a screen share at `fps` (ticket #29).
    StartStream {
        window_id: u32,
        title: String,
        fps: u32,
    },
    StopStream,
    /// Watch the stream of the participant with this identity.
    Watch {
        identity: String,
    },
    StopWatching,
    SetMuted(bool),
    SetDeafened(bool),
    /// Turn client-side microphone noise suppression on or off. Applied to
    /// the user's microphone before it is sent, whatever the media backend.
    SetNoiseSuppression(bool),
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
    /// The newest frame of the stream being watched (ticket #29).
    frames: FrameSlot,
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
        let frames: FrameSlot = Arc::new(Mutex::new(None));
        let task_state = Arc::clone(&state);
        let task_frames = Arc::clone(&frames);
        handle.spawn(async move { run(&mut rx, task_state, task_frames, ctx, ptt).await });
        Self { tx, state, frames }
    }

    /// A snapshot of the current voice state.
    pub fn state(&self) -> VoiceState {
        self.state.lock().unwrap().clone()
    }

    /// The newest frame of the stream being watched, with its sequence number
    /// (it changes with every frame). `None` when nothing is being watched.
    pub fn watched_frame(&self) -> Option<(u64, Arc<egui::ColorImage>)> {
        self.frames
            .lock()
            .unwrap()
            .as_ref()
            .map(|f| (f.seq, Arc::clone(&f.image)))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn join(
        &self,
        url: String,
        token: String,
        display_name: String,
        channel_id: uuid::Uuid,
        noise_suppression: bool,
        can_publish: bool,
        can_stream: bool,
    ) {
        let _ = self.tx.send(VoiceCommand::Join {
            url,
            token,
            display_name,
            channel_id,
            noise_suppression,
            can_publish,
            can_stream,
        });
    }

    /// Starts sharing a window as a screen share (ticket #29).
    pub fn start_stream(&self, window_id: u32, title: String, fps: u32) {
        let _ = self.tx.send(VoiceCommand::StartStream {
            window_id,
            title,
            fps,
        });
    }

    pub fn stop_stream(&self) {
        let _ = self.tx.send(VoiceCommand::StopStream);
    }

    /// Starts watching the stream of the participant with this identity.
    pub fn watch(&self, identity: String) {
        let _ = self.tx.send(VoiceCommand::Watch { identity });
    }

    pub fn stop_watching(&self) {
        let _ = self.tx.send(VoiceCommand::StopWatching);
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

    pub fn set_noise_suppression(&self, enabled: bool) {
        let _ = self.tx.send(VoiceCommand::SetNoiseSuppression(enabled));
    }

    /// Records the persisted noise suppression setting, so the panel shows the
    /// user's choice before the first join.
    pub fn init_noise_suppression(&self, enabled: bool) {
        self.state.lock().unwrap().noise_suppression = enabled;
    }
}

/// A live connection to one voice channel.
struct Session {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    /// The platform audio device module, kept alive so remote audio keeps
    /// playing. Its microphone is only used by the device fallback path.
    _audio: PlatformAudio,
    /// The client-side capture pipeline, kept alive while connected. `None`
    /// when the device fallback is used.
    _capture: Option<Capture>,
    /// Shared with the capture task: when it flips, the WebRTC audio processing
    /// module is rebuilt with noise suppression on or off.
    ns_flag: Arc<AtomicBool>,
    /// Ticks when the audio levels are due to be read.
    level_poll: tokio::time::Interval,
    /// When each participant's audio was last above [`SPEAKING_LEVEL`].
    last_loud: HashMap<ParticipantIdentity, Instant>,
    /// The screen share this user is sending, if any (ticket #29).
    stream: Option<OutgoingStream>,
    /// The stream this user is watching, if any (ticket #29).
    watch: Option<WatchTask>,
}

/// A screen share this user publishes: its track, and the capture that feeds it.
struct OutgoingStream {
    sid: TrackSid,
    /// Stops the window capture when the stream ends.
    _capture: CaptureHandle,
}

/// The task decoding someone else's stream for the UI (ticket #29).
struct WatchTask {
    identity: String,
    task: tokio::task::JoinHandle<()>,
    frames: FrameSlot,
}

impl Drop for WatchTask {
    /// Stops decoding and clears the picture, so the panel stops showing a
    /// stream that is no longer watched.
    fn drop(&mut self) {
        self.task.abort();
        *self.frames.lock().unwrap() = None;
    }
}

/// Keeps the client-side microphone capture alive. Dropping it stops the cpal
/// input stream and, with it, the microphone.
struct Capture {
    /// The cpal input stream; dropping it stops the microphone.
    _stream: Box<dyn StreamTrait + Send>,
    /// The task that runs captured frames through noise suppression and into
    /// the native source. Aborting it stops the pipeline.
    _task: tokio::task::JoinHandle<()>,
}

/// How many captured buffers the pipeline may queue before dropping new ones.
/// Each buffer is one cpal callback (a few ms); the queue only absorbs brief
/// hiccups in the consumer task, so a full queue drops audio rather than
/// stalling the capture thread.
const CAP_QUEUE: usize = 32;

/// Samples per channel in one 10 ms frame at `sample_rate`, which is what the
/// WebRTC audio processing module and the native source's fast path expect.
fn frame_samples(sample_rate: u32) -> usize {
    (sample_rate / 100) as usize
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
    noise_suppression: bool,
    can_publish: bool,
    can_stream: bool,
    state: &Arc<Mutex<VoiceState>>,
    ctx: &egui::Context,
    url: String,
    token: String,
    display_name: String,
    channel_id: uuid::Uuid,
    connect: C,
) where
    C: FnOnce(String, String, String, bool, bool) -> Fut,
    Fut: std::future::Future<Output = Result<Session, String>>,
{
    {
        let mut s = state.lock().unwrap();
        s.begin_join();
    }
    ctx.request_repaint();
    match connect(url, token, display_name, noise_suppression, can_publish).await {
        Ok(sess) => {
            *session = Some(sess);
            {
                let mut s = state.lock().unwrap();
                s.finish_join(channel_id, muted, deafened);
                s.noise_suppression = noise_suppression;
                s.can_stream = can_stream;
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
    frames: FrameSlot,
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
                        noise_suppression: ns,
                        can_publish,
                        can_stream,
                    } => {
                        // Copy the PTT state out first: the borrow guard must
                        // not live across the await below.
                        let ptt = *ptt_rx.borrow();
                        do_join(
                            &mut session,
                            muted,
                            deafened,
                            ptt,
                            ns,
                            can_publish,
                            can_stream,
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
                    // Not in a room: nothing to stop, nothing to share.
                    VoiceCommand::Leave
                    | VoiceCommand::StartStream { .. }
                    | VoiceCommand::StopStream
                    | VoiceCommand::Watch { .. }
                    | VoiceCommand::StopWatching => {}
                    VoiceCommand::SetMuted(m) => muted = m,
                    VoiceCommand::SetDeafened(d) => deafened = d,
                    VoiceCommand::SetNoiseSuppression(ns) => {
                        // Kept for the next join; there is no microphone yet.
                        state.lock().unwrap().noise_suppression = ns;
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
                                s.clear_streams();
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
                        check_streams(sess, &state).await;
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
                                s.clear_streams();
                            }
                            VoiceCommand::StartStream { window_id, title, fps } => {
                                start_stream(sess, &state, window_id, title, fps).await;
                            }
                            VoiceCommand::StopStream => {
                                stop_stream(sess, &state).await;
                            }
                            VoiceCommand::Watch { identity } => {
                                start_watch(sess, &state, &frames, &ctx, identity);
                            }
                            VoiceCommand::StopWatching => {
                                sess.watch = None;
                                state.lock().unwrap().watching = None;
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
                            VoiceCommand::SetNoiseSuppression(ns) => {
                                // Applied to the user's microphone before it is
                                // sent, so listeners hear the difference: the
                                // capture task rebuilds the audio processing
                                // module with noise suppression on or off.
                                sess.ns_flag.store(ns, Ordering::Relaxed);
                                state.lock().unwrap().noise_suppression = ns;
                            }
                            VoiceCommand::Join {
                                url,
                                token,
                                display_name,
                                channel_id,
                                noise_suppression: ns,
                                can_publish,
                                can_stream,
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
                                    ns,
                                    can_publish,
                                    can_stream,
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
/// The microphone is captured client-side (cpal) and pushed into a native
/// WebRTC source, so noise suppression is applied to the user's audio before
/// it is sent. If the client-side pipeline cannot start, the platform audio
/// device is used instead: audio still works, but noise suppression does not.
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
    noise_suppression: bool,
    can_publish: bool,
) -> Result<Session, String> {
    let ns_flag = Arc::new(AtomicBool::new(noise_suppression));

    // The platform audio device module is what plays other people's audio, so
    // it is always created. Its own microphone is only used when the
    // client-side capture pipeline cannot start: recording is initialised
    // lazily, when a track using the device source is published, so keeping
    // this alive does not compete with the client-side capture.
    let audio = PlatformAudio::new().map_err(|e| format!("audio device: {e}"))?;

    let mut options = RoomOptions::default();
    // A listen-only member publishes nothing: the media server would reject
    // the publish and fail the whole connection.
    let mut capture = None;
    if can_publish {
        // The client-side capture pipeline is preferred: it is the only way to
        // get noise suppression on desktop, where the platform audio
        // processing is a no-op. Fall back to the platform audio device if it
        // cannot start.
        let (mic, cap) = match start_capture(noise_suppression, ns_flag.clone()) {
            Ok((mic, cap)) => (mic, Some(cap)),
            Err(err) => {
                tracing::warn!(%err, "client-side microphone capture unavailable; using the platform audio device");
                (
                    LocalAudioTrack::create_audio_track("mic", audio.rtc_source()),
                    None,
                )
            }
        };
        // The media server only detects active speakers on tracks marked as a
        // microphone; without the source nobody is ever shown as speaking.
        let publish = TrackPublishOptions {
            source: TrackSource::Microphone,
            ..Default::default()
        };
        options.publish_tracks = vec![(LocalTrack::Audio(mic), publish)];
        capture = cap;
    }

    let (room, events) = Room::connect(&url, &token, options)
        .await
        .map_err(|e| format!("{e}"))?;

    Ok(Session {
        room,
        events,
        _audio: audio,
        _capture: capture,
        ns_flag,
        level_poll: tokio::time::interval(LEVEL_POLL),
        last_loud: HashMap::new(),
        stream: None,
        watch: None,
    })
}

/// Starts the client-side microphone capture: a cpal input stream feeds a
/// native WebRTC audio source through the WebRTC audio processing module, so
/// noise suppression is applied to the user's audio before it is sent.
///
/// Returns the track to publish and the [`Capture`] that keeps the pipeline
/// alive. Errors when no input device or usable configuration is available;
/// the caller then falls back to the platform audio device.
fn start_capture(
    noise_suppression: bool,
    ns_flag: Arc<AtomicBool>,
) -> Result<(LocalAudioTrack, Capture), String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "no microphone input device".to_string())?;

    let (tx, rx) = mpsc::channel::<Vec<i16>>(CAP_QUEUE);

    // Prefer 48 kHz mono, the rate the WebRTC audio processing module is built
    // around; fall back to whatever the device offers. The callback reads the
    // actual format and channel count from each buffer, so it serves both.
    let preferred = cpal::StreamConfig {
        channels: 1,
        sample_rate: 48_000,
        buffer_size: cpal::BufferSize::Default,
    };
    let (stream, sample_rate) = match device.build_input_stream_raw(
        preferred,
        cpal::SampleFormat::I16,
        capture_callback(tx.clone(), 1),
        |e| tracing::warn!(%e, "microphone capture stream error"),
        None,
    ) {
        Ok(stream) => (stream, 48_000),
        Err(_) => {
            let config = device
                .default_input_config()
                .map_err(|e| format!("input config: {e}"))?;
            let channels = config.channels();
            let stream = device
                .build_input_stream_raw(
                    config.config(),
                    config.sample_format(),
                    capture_callback(tx, channels),
                    |e| tracing::warn!(%e, "microphone capture stream error"),
                    None,
                )
                .map_err(|e| format!("input stream: {e}"))?;
            (stream, config.sample_rate())
        }
    };
    stream
        .play()
        .map_err(|e| format!("microphone stream: {e}"))?;

    // The native source is always mono: the callback downmixes, and the audio
    // processing module works on mono. queue_size_ms = 0 selects the fast
    // path, which delivers each 10 ms frame synchronously.
    let source = NativeAudioSource::new(
        AudioSourceOptions {
            echo_cancellation: false,
            noise_suppression,
            auto_gain_control: false,
        },
        sample_rate,
        1,
        0,
    );
    let task = spawn_capture_task(rx, source.clone(), ns_flag, sample_rate);
    let mic = LocalAudioTrack::create_audio_track("mic", RtcAudioSource::Native(source));

    Ok((
        mic,
        Capture {
            _stream: Box::new(stream),
            _task: task,
        },
    ))
}

/// Builds the cpal data callback: converts each buffer to mono i16 and queues
/// it for the consumer task. The callback reads the sample format from the
/// buffer itself, so it works for any device sample format.
fn capture_callback(
    tx: mpsc::Sender<Vec<i16>>,
    channels: u16,
) -> impl FnMut(&cpal::Data, &cpal::InputCallbackInfo) + Send + 'static {
    let channels = channels as usize;
    move |data: &cpal::Data, _info: &cpal::InputCallbackInfo| {
        let mono: Vec<i16> = match data.sample_format() {
            cpal::SampleFormat::I16 => match data.as_slice::<i16>() {
                Some(src) => downmix(src, channels),
                None => return,
            },
            cpal::SampleFormat::F32 => match data.as_slice::<f32>() {
                Some(src) => downmix_f32(src, channels),
                None => return,
            },
            // Other formats are not expected from a microphone; skip them.
            _ => return,
        };
        if !mono.is_empty() {
            // Drop this buffer if the queue is full so the capture thread never
            // blocks; the consumer catches up on the next buffers.
            let _ = tx.try_send(mono);
        }
    }
}

/// Averages interleaved i16 samples down to mono.
fn downmix(src: &[i16], channels: usize) -> Vec<i16> {
    if channels <= 1 {
        return src.to_vec();
    }
    src.chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|&s| s as i32).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

/// Converts f32 samples to i16 and averages interleaved samples down to mono.
fn downmix_f32(src: &[f32], channels: usize) -> Vec<i16> {
    let scale = i16::MAX as f32;
    if channels <= 1 {
        return src
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * scale) as i16)
            .collect();
    }
    src.chunks(channels)
        .map(|frame| {
            let sum: f32 = frame.iter().map(|&s| s.clamp(-1.0, 1.0)).sum();
            (sum / channels as f32 * scale) as i16
        })
        .collect()
}

/// Runs captured buffers through the WebRTC audio processing module and into
/// the native source. Noise suppression is applied here, before the audio is
/// sent; the [`AtomicBool`] flag lets the user toggle it mid-call by rebuilding
/// the processing module.
fn spawn_capture_task(
    mut rx: mpsc::Receiver<Vec<i16>>,
    source: NativeAudioSource,
    ns_flag: Arc<AtomicBool>,
    sample_rate: u32,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // The audio processing module only supports a fixed set of rates; for
        // anything else the audio passes through unprocessed.
        let apm_supported = matches!(sample_rate, 8000 | 16000 | 32000 | 48000);
        let mut current_ns = ns_flag.load(Ordering::Relaxed);
        let mut apm = if apm_supported {
            Some(create_apm(false, false, true, current_ns))
        } else {
            None
        };
        let frame_len = frame_samples(sample_rate);
        // Samples that are not yet a whole 10 ms frame.
        let mut pending: Vec<i16> = Vec::new();

        while let Some(chunk) = rx.recv().await {
            // Rebuild the processing module when the noise suppression flag
            // flips, so the change takes effect mid-call.
            let want_ns = ns_flag.load(Ordering::Relaxed);
            if want_ns != current_ns {
                current_ns = want_ns;
                if apm_supported {
                    apm = Some(create_apm(false, false, true, want_ns));
                }
            }

            pending.extend_from_slice(&chunk);

            // Process and send whole 10 ms frames.
            while pending.len() >= frame_len {
                let frame_in: Vec<i16> = pending.drain(..frame_len).collect();
                let mut frame_out = vec![0i16; frame_len];
                let mut processed = false;
                if let Some(apm) = apm.as_mut().and_then(|ptr| ptr.as_mut()) {
                    let rc = unsafe {
                        apm.process_stream(
                            frame_in.as_ptr(),
                            frame_len,
                            frame_out.as_mut_ptr(),
                            frame_len,
                            sample_rate as i32,
                            1,
                        )
                    };
                    processed = rc == 0;
                }
                if !processed {
                    frame_out = frame_in;
                }

                let frame = AudioFrame {
                    data: Cow::Owned(frame_out),
                    sample_rate,
                    num_channels: 1,
                    samples_per_channel: frame_len as u32,
                };
                if source.capture_frame(&frame).await.is_err() {
                    return;
                }
            }
        }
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

/// Starts sharing a window as a screen share (ticket #29). The server must
/// have granted streaming in this channel; a failure is shown in the panel.
async fn start_stream(
    sess: &mut Session,
    state: &Arc<Mutex<VoiceState>>,
    window_id: u32,
    title: String,
    fps: u32,
) {
    if sess.stream.is_some() {
        return;
    }
    if !state.lock().unwrap().can_stream {
        state.lock().unwrap().stream_error =
            Some("You are not allowed to stream in this channel.".into());
        return;
    }
    // Only owned handles cross the await: the session itself is not Sync.
    let local = sess.room.local_participant();
    match share_window(local, window_id, fps).await {
        Ok(outgoing) => {
            sess.stream = Some(outgoing);
            let mut s = state.lock().unwrap();
            s.streaming = Some(StreamInfo { title, fps });
            s.stream_error = None;
        }
        Err(err) => {
            state.lock().unwrap().stream_error = Some(err);
        }
    }
}

/// Captures the window and publishes it as a screen share. The stream carries
/// video only: game audio is not captured (see [`stream::GAME_AUDIO_UNAVAILABLE`]).
async fn share_window(
    local: LocalParticipant,
    window_id: u32,
    fps: u32,
) -> Result<OutgoingStream, String> {
    let (source, capture) = stream::start_capture(window_id, fps)?;
    let track = LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(source));
    let options = TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: VideoCodec::VP8,
        video_encoding: Some(VideoEncoding {
            max_bitrate: stream::max_bitrate(fps),
            max_framerate: f64::from(fps),
        }),
        simulcast: false,
        ..Default::default()
    };
    let publication = local
        .publish_track(LocalTrack::Video(track), options)
        .await
        .map_err(|e| format!("could not share the stream: {e}"))?;
    Ok(OutgoingStream {
        sid: publication.sid(),
        _capture: capture,
    })
}

/// Stops the local screen share, if one is running.
async fn stop_stream(sess: &mut Session, state: &Arc<Mutex<VoiceState>>) {
    if let Some(outgoing) = sess.stream.take() {
        let _ = sess
            .room
            .local_participant()
            .unpublish_track(&outgoing.sid)
            .await;
    }
    state.lock().unwrap().streaming = None;
}

/// Whether the participant with this identity currently shares a screen.
fn is_streaming(sess: &Session, identity: &str) -> bool {
    sess.room.remote_participants().into_values().any(|remote| {
        remote.identity().to_string() == identity
            && remote
                .track_publications()
                .into_values()
                .any(|p| p.source() == TrackSource::Screenshare)
    })
}

/// Starts watching someone's stream (ticket #29). One stream is watched at a
/// time: the previous one stops.
fn start_watch(
    sess: &mut Session,
    state: &Arc<Mutex<VoiceState>>,
    frames: &FrameSlot,
    ctx: &egui::Context,
    identity: String,
) {
    sess.watch = None;
    let mut video = None;
    for remote in sess.room.remote_participants().into_values() {
        if remote.identity().to_string() != identity {
            continue;
        }
        for publication in remote.track_publications().into_values() {
            if publication.source() != TrackSource::Screenshare {
                continue;
            }
            if let Some(RemoteTrack::Video(track)) = publication.track() {
                video = Some(track);
            }
        }
    }
    let Some(track) = video else {
        state.lock().unwrap().stream_error = Some("That stream is not live yet.".into());
        return;
    };
    let task = tokio::spawn(stream::show_stream(
        track.rtc_track(),
        Arc::clone(frames),
        ctx.clone(),
    ));
    sess.watch = Some(WatchTask {
        identity: identity.clone(),
        task,
        frames: Arc::clone(frames),
    });
    let mut s = state.lock().unwrap();
    s.watching = Some(identity);
    s.stream_error = None;
}

/// Runs on each poll: ends our stream when its capture stopped, and stops
/// watching a stream that has ended (ticket #29).
async fn check_streams(sess: &mut Session, state: &Arc<Mutex<VoiceState>>) {
    let capture_error = sess.stream.as_ref().and_then(|s| s._capture.error());
    if let Some(error) = capture_error {
        stop_stream(sess, state).await;
        state.lock().unwrap().stream_error = Some(format!("Streaming stopped: {error}"));
    }
    let ended = sess
        .watch
        .as_ref()
        .is_some_and(|w| w.task.is_finished() || !is_streaming(sess, &w.identity));
    if ended {
        sess.watch = None;
        state.lock().unwrap().watching = None;
    }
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
        streaming: sess.stream.is_some(),
    });

    for remote in sess.room.remote_participants().values() {
        let muted = remote
            .track_publications()
            .values()
            .any(|p| p.kind() == TrackKind::Audio && p.is_muted());
        participants.push(VoiceParticipant {
            identity: remote.identity().to_string(),
            name: remote.name(),
            speaking: !muted && (remote.is_speaking() || loud(remote.identity())),
            muted,
            is_self: false,
            streaming: remote
                .track_publications()
                .values()
                .any(|p| p.source() == TrackSource::Screenshare),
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
            identity: format!("id-{name}"),
            name: name.to_string(),
            speaking: false,
            muted: false,
            is_self: false,
            streaming: false,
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
            true,
            false,
            &state,
            &ctx,
            "wss://new.example".to_string(),
            "token-for-the-new-channel".to_string(),
            "me".to_string(),
            new_channel,
            |url, token, _display_name, _noise_suppression, _can_publish| {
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

    /// Deterministic pseudo-random samples, so the tests are reproducible.
    fn noise_samples(n: usize, seed: &mut u32) -> Vec<i16> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((*seed >> 16) as i16 % 4_000) - 2_000
            })
            .collect()
    }

    /// Runs `signal` through the audio processing module with noise suppression
    /// on or off, in 10 ms frames like the capture task does.
    fn process(signal: &[i16], noise_suppression: bool, rate: u32) -> Vec<i16> {
        let frame_len = frame_samples(rate);
        let mut apm = create_apm(false, false, true, noise_suppression);
        let mut out = Vec::with_capacity(signal.len());
        for chunk in signal.chunks(frame_len) {
            let mut frame_out = vec![0i16; frame_len];
            let rc = unsafe {
                apm.as_mut().unwrap().process_stream(
                    chunk.as_ptr(),
                    chunk.len(),
                    frame_out.as_mut_ptr(),
                    frame_len,
                    rate as i32,
                    1,
                )
            };
            assert_eq!(rc, 0, "audio processing module failed");
            out.extend_from_slice(&frame_out);
        }
        out
    }

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    /// Steady background noise (a fan or a hiss) is clearly reduced for
    /// listeners when noise suppression is on, while speech stays intelligible.
    #[test]
    fn noise_suppression_reduces_background_noise_and_keeps_speech() {
        let rate = 48_000u32;
        let mut seed = 12_345u32;

        // 2 s of steady hiss, then 1 s of speech-like sound: a tone whose
        // amplitude rises and falls, so it is not steady like the noise.
        let hiss = 2 * rate as usize;
        let mut signal = noise_samples(hiss, &mut seed);
        for (i, tone) in noise_samples(rate as usize, &mut seed)
            .into_iter()
            .enumerate()
        {
            let t = i as f64 / rate as f64;
            let envelope = 0.5 + 0.5 * (2.0 * std::f64::consts::PI * 3.0 * t).sin();
            let sample = (2.0 * std::f64::consts::PI * 220.0 * t).sin() * 8_000.0 * envelope;
            signal.push((sample + tone as f64 * 0.1) as i16);
        }

        // Both runs process the same signal in one pass, like the capture task.
        let hiss_on = &process(&signal, true, rate)[..hiss];
        let hiss_off = &process(&signal, false, rate)[..hiss];
        let speech_on = &process(&signal, true, rate)[hiss..];
        let speech_off = &process(&signal, false, rate)[hiss..];

        // The steady noise is clearly quieter with suppression on.
        assert!(
            rms(hiss_on) < rms(hiss_off) * 0.5,
            "steady noise not reduced: on {:.1}, off {:.1}",
            rms(hiss_on),
            rms(hiss_off)
        );
        // Speech is not silenced: most of its level survives.
        assert!(
            rms(speech_on) > rms(speech_off) * 0.5,
            "speech attenuated too much: on {:.1}, off {:.1}",
            rms(speech_on),
            rms(speech_off)
        );
    }

    /// The capture pipeline works in 10 ms frames.
    #[test]
    fn frame_is_ten_milliseconds() {
        assert_eq!(frame_samples(48_000), 480);
        assert_eq!(frame_samples(16_000), 160);
    }

    /// Interleaved device buffers are averaged down to the mono the audio
    /// processing module and the native source expect.
    #[test]
    fn downmix_averages_channels() {
        assert_eq!(downmix(&[1_000, -1_000, 2_000, 0], 2), vec![0, 1_000]);
        assert_eq!(downmix_f32(&[1.0, -1.0], 2), vec![0]);
        assert_eq!(downmix_f32(&[0.5], 1), vec![i16::MAX / 2]);
    }
}
