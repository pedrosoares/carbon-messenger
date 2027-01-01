//! Voice channels: connects to the media server (the self-hosted LiveKit
//! backend, chosen by the server's configuration) and keeps the state the UI
//! shows: who is connected, who is speaking, and the local mute/deafen flags.
//!
//! The LiveKit room runs on a background Tokio task. The UI thread only sends
//! [`VoiceCommand`]s and reads the shared [`VoiceState`], so it never blocks
//! on the network or on audio.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::StreamExt;
use livekit::options::{VideoCodec, VideoEncoding};
use livekit::prelude::*;
use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use livekit::webrtc::stats::RtcStats;
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use livekit::webrtc::video_track::RtcVideoTrack;
use livekit::PlatformAudio;
use nokhwa::pixel_format::RgbAFormat;
use nokhwa::utils::{
    CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
};
use nokhwa::Camera;
use tokio::sync::{mpsc, oneshot, watch};
use webrtc_sys::apm::ffi::create_apm;

use crate::screen::{self, CaptureTarget, ScreenCapture, ShareFrame};
use crate::stream::{self, CaptureHandle, FrameSlot};
use crate::voice_cloudflare::{
    is_share_track, CloudflareCall, RemoteVideo as CloudflareVideo, VoiceMedia,
};
use carbonis_protocol::cloudflare_source;

/// The webcam capture size and frame rate. Small enough to encode and decode
/// comfortably on a home connection; the media server adapts from here.
const CAMERA_WIDTH: u32 = 640;
const CAMERA_HEIGHT: u32 = 480;
const CAMERA_FPS: u32 = 30;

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
    /// The participant's identity on the media server (their Carbonis user id);
    /// the key the volume is stored under.
    pub identity: String,
    pub name: String,
    pub speaking: bool,
    /// True when the participant's microphone is muted on the server side.
    pub muted: bool,
    pub is_self: bool,
    /// True while the participant shares a game or screen (ticket #29).
    pub streaming: bool,
    /// This listener's receive volume for the participant, 0 to [`VOLUME_MAX`].
    pub volume: f32,
}

/// What the local user is streaming (ticket #29).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamInfo {
    /// The title of the window being streamed.
    pub title: String,
    /// The frame rate the stream is sent at.
    pub fps: u32,
}

/// One participant's live webcam video, shared with the UI (ticket #9).
///
/// The frame-reading task replaces [`VoiceVideo::frame`] as new frames
/// arrive; the UI reads the latest one. The `Arc<Mutex<..>>` is shared, so a
/// clone of a `VoiceVideo` always sees the newest frame.
#[derive(Clone)]
pub struct VoiceVideo {
    /// The participant's identity, a stable key for the video grid.
    pub identity: String,
    /// The participant's display name.
    pub name: String,
    /// The latest frame, or `None` before the first frame arrives.
    pub frame: Arc<Mutex<Option<LatestFrame>>>,
    /// The local user's own webcam, shown mirrored.
    pub is_self: bool,
}

/// One decoded video frame. `seq` counts the frames of one track, so the UI
/// uploads a new texture only when a newer frame has arrived.
#[derive(Clone)]
pub struct LatestFrame {
    pub seq: u64,
    pub image: egui::ColorImage,
}

impl std::fmt::Debug for VoiceVideo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceVideo")
            .field("identity", &self.identity)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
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
    /// True when the token does not allow publishing (no Speak, or a stage
    /// audience member): the user hears the channel but cannot talk, so the
    /// panel offers no Mute control (ticket #54).
    pub listen_only: bool,
    /// Whether microphone noise suppression is currently applied.
    pub noise_suppression: bool,
    /// Everyone in the channel, the local user first.
    pub participants: Vec<VoiceParticipant>,
    /// The last error, shown to the user until the next successful join.
    pub error: Option<String>,
    /// Whether the local user's webcam is being published (ticket #9).
    pub camera_on: bool,
    /// Whether the server's token allows publishing webcam video. When false
    /// the camera button is disabled: the media server would reject the
    /// publish.
    pub can_publish_video: bool,
    /// The last webcam error (no camera found, access denied), shown to the
    /// user. Cleared on the next successful camera start.
    pub camera_error: Option<String>,
    /// Live webcam video for the grid, the local user's own first.
    pub videos: Vec<VoiceVideo>,
    /// Whether the server lets the user share a screen or game in this
    /// channel (tickets #28, #29). Set from the voice-token response.
    pub can_stream: bool,
    /// The stream the local user is sending, if any (ticket #29).
    pub streaming: Option<StreamInfo>,
    /// The identity of the participant whose stream is being watched, if any.
    pub watching: Option<String>,
    /// The last streaming error, shown until the next stream starts.
    pub stream_error: Option<String>,
    /// The user is sharing their screen right now (ticket #28).
    pub sharing: bool,
    /// Everyone in the channel who is sharing a screen, the local user included.
    pub screen_shares: Vec<ScreenShare>,
}

/// A screen share in the channel (ticket #28).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenShare {
    /// The sharer's media-server identity; keys the frames in [`VoiceManager::share_frame`].
    pub identity: String,
    /// The name shown for the sharer.
    pub sharer: String,
    /// The share is the local user's own.
    pub is_self: bool,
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
        self.listen_only = false;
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
        self.sharing = false;
        self.screen_shares.clear();
    }
}

/// Commands from the UI to the voice task.
pub enum VoiceCommand {
    /// Connect to a voice channel with a token the server issued after
    /// checking join permission. `can_publish` comes from the server's token
    /// response: when false (a stage audience member) the microphone is not
    /// published at all, because the media server would reject the publish
    /// and fail the whole connection. `can_publish_video` likewise gates the
    /// webcam (ticket #9).
    Join {
        url: String,
        token: String,
        display_name: String,
        channel_id: uuid::Uuid,
        /// Whether microphone noise suppression should be applied.
        noise_suppression: bool,
        can_publish: bool,
        can_publish_video: bool,
        /// Whether the server allows streaming a game in this channel.
        can_stream: bool,
        /// Which media backend to connect to (ticket #10).
        media: VoiceMedia,
    },
    Leave,
    /// Start sharing the given screen or window into the current channel
    /// (ticket #28).
    StartShare(CaptureTarget),
    /// Stop the screen share; viewers see it end.
    StopShare,
    /// Share the window with this id as a game stream at `fps` (ticket #29).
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
    /// Turn the local webcam on or off (ticket #9).
    SetCamera(bool),
    /// Set how loudly this listener hears one participant. The volume is
    /// stored per participant and survives rejoining and restarting.
    SetVolume {
        identity: String,
        volume: f32,
    },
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
    /// The latest decoded frame of each sharer, keyed by identity (ticket #28).
    frames: Frames,
    /// The newest frame of the stream being watched (ticket #29).
    watch_frames: FrameSlot,
}

/// The latest decoded frame per sharer, shared between the voice task (which
/// writes it) and the UI (which reads it).
type Frames = Arc<Mutex<HashMap<String, Arc<ShareFrame>>>>;

impl VoiceManager {
    /// Starts the voice task on the given runtime handle.
    ///
    /// `ctx` is used to wake the UI whenever the voice state changes, so the
    /// panel updates without the user moving or clicking (as `net::spawn`
    /// does for chat events).
    pub fn spawn(handle: &tokio::runtime::Handle, ctx: egui::Context, ptt: PttControl) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(VoiceState::default()));
        let frames: Frames = Arc::new(Mutex::new(HashMap::new()));
        let watch_frames: FrameSlot = Arc::new(Mutex::new(None));
        let task_state = Arc::clone(&state);
        let task_frames = Arc::clone(&frames);
        let task_watch_frames = Arc::clone(&watch_frames);
        handle.spawn(async move {
            run(
                &mut rx,
                task_state,
                task_frames,
                task_watch_frames,
                ctx,
                ptt,
            )
            .await
        });
        Self {
            tx,
            state,
            frames,
            watch_frames,
        }
    }

    /// The latest frame of a sharer, if one has arrived.
    pub fn share_frame(&self, identity: &str) -> Option<Arc<ShareFrame>> {
        self.frames.lock().unwrap().get(identity).cloned()
    }

    /// Starts sharing `target` into the current channel.
    pub fn start_share(&self, target: CaptureTarget) {
        let _ = self.tx.send(VoiceCommand::StartShare(target));
    }

    /// Stops the current screen share.
    pub fn stop_share(&self) {
        let _ = self.tx.send(VoiceCommand::StopShare);
    }

    /// Records whether the user may share a screen in the channel they are
    /// about to join, from the server's token response (ticket #28).
    pub fn set_can_stream(&self, can_stream: bool) {
        self.state.lock().unwrap().can_stream = can_stream;
    }

    /// A snapshot of the current voice state.
    pub fn state(&self) -> VoiceState {
        self.state.lock().unwrap().clone()
    }

    /// The newest frame of the stream being watched, with its sequence number
    /// (it changes with every frame). `None` when nothing is being watched.
    pub fn watched_frame(&self) -> Option<(u64, Arc<egui::ColorImage>)> {
        self.watch_frames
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
        can_publish_video: bool,
        can_stream: bool,
        media: VoiceMedia,
    ) {
        let _ = self.tx.send(VoiceCommand::Join {
            url,
            token,
            display_name,
            channel_id,
            noise_suppression,
            can_publish,
            can_publish_video,
            can_stream,
            media,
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

    /// Turns the local webcam on or off (ticket #9).
    pub fn set_camera(&self, on: bool) {
        let _ = self.tx.send(VoiceCommand::SetCamera(on));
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

    pub fn set_noise_suppression(&self, enabled: bool) {
        let _ = self.tx.send(VoiceCommand::SetNoiseSuppression(enabled));
    }

    /// Records the persisted noise suppression setting, so the panel shows the
    /// user's choice before the first join.
    pub fn init_noise_suppression(&self, enabled: bool) {
        self.state.lock().unwrap().noise_suppression = enabled;
    }
}

/// A running local webcam capture (ticket #9).
struct CameraHandle {
    /// Set to true to stop the capture thread and close the camera.
    stop: Arc<AtomicBool>,
    /// The published track's SID, used to unpublish when the camera turns off.
    /// `None` on the Cloudflare backend, which unpublishes by source name.
    sid: Option<TrackSid>,
    /// What the user sees of their own camera.
    preview: VoiceVideo,
}

/// A live connection to one voice channel.
struct Session {
    /// The LiveKit room; `None` on the Cloudflare backend.
    room: Option<Room>,
    /// The Cloudflare call; `None` on the LiveKit backend (ticket #10).
    cloudflare: Option<CloudflareCall>,
    /// LiveKit room events. On the Cloudflare backend this never yields: the
    /// call keeps its sender alive and sends nothing.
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
    /// Per-participant receive volumes, keyed by participant identity.
    volumes: HashMap<String, f32>,
    /// The receive mixer: taps every remote audio track, applies each
    /// participant's volume and plays the mix through the output device.
    mixer: Mixer,
    /// The local user's screen share, while they share one (ticket #28).
    share: Option<Share>,
    /// The decoding tasks for other people's screen shares, by identity, with
    /// the track sid each one decodes. Aborted when the share ends or the
    /// session closes.
    viewers: HashMap<String, (String, tokio::task::JoinHandle<()>)>,
    /// The screen share this user is sending, if any (ticket #29).
    stream: Option<OutgoingStream>,
    /// The stream this user is watching, if any (ticket #29).
    watch: Option<WatchTask>,
    /// The running webcam capture, if the camera is on.
    camera: Option<CameraHandle>,
    /// Live video from remote participants, keyed by identity.
    videos: BTreeMap<String, RemoteVideo>,
}

/// One remote participant's subscribed camera track and the task that
/// decodes its frames.
struct RemoteVideo {
    /// The track this entry reads, as its SID (LiveKit) or session and track
    /// name (Cloudflare); a new track (republished) gets a new entry.
    sid: String,
    view: VoiceVideo,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    /// Leaving or losing the room stops the camera thread, the screen share
    /// viewers and the readers of remote video, so nothing keeps running for a
    /// call that is over.
    fn drop(&mut self) {
        if let Some(camera) = &self.camera {
            camera.stop.store(true, Ordering::Relaxed);
        }
        for (_, handle) in self.viewers.values() {
            handle.abort();
        }
        for video in self.videos.values() {
            video.reader.abort();
        }
    }
}

/// The local user's running screen share: the published track and the capture
/// that feeds it. Dropping it stops the capture.
struct Share {
    /// `None` on the Cloudflare backend, which unpublishes by source name.
    sid: Option<TrackSid>,
    /// The audio of the share (ticket #30); `None` when no system audio
    /// monitor is available, so the share is video only.
    audio: Option<OutgoingAudio>,
    _capture: ScreenCapture,
}

/// The audio of a screen share or game stream this user publishes (ticket #30).
struct OutgoingAudio {
    /// `None` on the Cloudflare backend, which unpublishes by source name.
    sid: Option<TrackSid>,
    /// The cpal monitor capture feeding the audio track; dropping it stops
    /// the audio.
    _capture: Capture,
}

/// A game stream this user sends (ticket #29): its video track, the capture
/// that feeds it, and its audio.
struct OutgoingStream {
    /// `None` on the Cloudflare backend, which unpublishes by source name.
    sid: Option<TrackSid>,
    /// The game's audio (ticket #30); `None` when no system audio monitor is
    /// available, so the stream is video only.
    audio: Option<OutgoingAudio>,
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
    can_publish_video: bool,
    can_stream: bool,
    volumes: &HashMap<String, f32>,
    state: &Arc<Mutex<VoiceState>>,
    ctx: &egui::Context,
    url: String,
    token: String,
    display_name: String,
    channel_id: uuid::Uuid,
    media: VoiceMedia,
    connect: C,
) where
    C: FnOnce(String, String, String, HashMap<String, f32>, bool, bool, VoiceMedia) -> Fut,
    Fut: std::future::Future<Output = Result<Session, String>>,
{
    {
        let mut s = state.lock().unwrap();
        s.status = VoiceStatus::Connecting;
        s.error = None;
        s.can_publish_video = can_publish_video;
        s.camera_error = None;
        s.begin_join();
    }
    ctx.request_repaint();
    match connect(
        url,
        token,
        display_name,
        volumes.clone(),
        noise_suppression,
        can_publish,
        media,
    )
    .await
    {
        Ok(sess) => {
            // Tap every remote audio track that is already subscribed; later
            // ones arrive as TrackSubscribed events.
            if let Some(room) = sess.room.as_ref() {
                for p in room.remote_participants().values() {
                    for pub_ in p.track_publications().values() {
                        if let Some(RemoteTrack::Audio(at)) = pub_.track() {
                            sess.mixer.tap(p.identity().clone(), at);
                        }
                    }
                }
            }
            *session = Some(sess);
            {
                let mut s = state.lock().unwrap();
                s.finish_join(channel_id, muted, deafened);
                s.noise_suppression = noise_suppression;
                s.can_stream = can_stream;
                s.listen_only = !can_publish;
                // A fresh connection has no camera running yet.
                s.camera_on = false;
                s.videos.clear();
            }
            ctx.request_repaint();
            // Re-apply the user's flags to the fresh room.
            if let Some(sess) = session.as_mut() {
                apply_mute(sess, muted, ptt);
                apply_deafen(sess, deafened);
                refresh_participants(sess, state);
                ctx.request_repaint();
            }
        }
        Err(err) => {
            let mut s = state.lock().unwrap();
            s.fail_join(err);
            s.videos.clear();
        }
    }
    ctx.request_repaint();
}

async fn run(
    rx: &mut mpsc::UnboundedReceiver<VoiceCommand>,
    state: Arc<Mutex<VoiceState>>,
    frames: Frames,
    watch_frames: FrameSlot,
    ctx: egui::Context,
    ptt: PttControl,
) {
    let mut session: Option<Session> = None;
    // Mute/deafen flags survive a reconnect so the user's choice is kept.
    let mut muted = false;
    let mut deafened = false;
    // Whether the user wants the webcam on; re-applied after a rejoin.
    let mut camera_on = false;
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
                        noise_suppression: ns,
                        can_publish,
                        can_publish_video,
                        can_stream,
                        media,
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
                            can_publish_video,
                            can_stream,
                            &volumes,
                            &state,
                            &ctx,
                            url,
                            token,
                            display_name,
                            channel_id,
                            media,
                            connect,
                        )
                        .await;
                    }
                    // Not in a room: nothing to stop, nothing to share.
                    VoiceCommand::Leave
                    | VoiceCommand::StartShare(_)
                    | VoiceCommand::StopShare
                    | VoiceCommand::StartStream { .. }
                    | VoiceCommand::StopStream
                    | VoiceCommand::Watch { .. }
                    | VoiceCommand::StopWatching => {}
                    // Kept for the next join, and shown right away.
                    VoiceCommand::SetMuted(m) => {
                        muted = m;
                        state.lock().unwrap().muted = m;
                        ctx.request_repaint();
                    }
                    VoiceCommand::SetDeafened(d) => {
                        deafened = d;
                        state.lock().unwrap().deafened = d;
                        ctx.request_repaint();
                    }
                    VoiceCommand::SetCamera(on) => camera_on = on,
                    VoiceCommand::SetVolume { identity, volume } => {
                        let volume = volume.clamp(VOLUME_MIN, VOLUME_MAX);
                        volumes.insert(identity, volume);
                        crate::config::VoiceVolumes {
                            volumes: volumes.clone(),
                        }
                        .save();
                    }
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
                            | RoomEvent::TrackPublished { .. }
                            | RoomEvent::TrackMuted { .. }
                            | RoomEvent::TrackUnmuted { .. }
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
                                refresh_shares(sess, &state, &frames, &ctx);
                                refresh_videos(sess, &state, &ctx);
                                ctx.request_repaint();
                                // A track published while deafened must start
                                // disabled.
                                apply_deafen(sess, deafened);
                            }
                            // A track that went away must leave the mixer,
                            // or its queue would keep playing stale audio.
                            RoomEvent::TrackUnsubscribed { track, .. } => {
                                if let RemoteTrack::Audio(at) = track {
                                    sess.mixer.untap(at.sid().as_str());
                                }
                                refresh_participants(sess, &state);
                                refresh_shares(sess, &state, &frames, &ctx);
                                refresh_videos(sess, &state, &ctx);
                                ctx.request_repaint();
                            }
                            RoomEvent::TrackUnpublished { publication, .. } => {
                                sess.mixer.untap(publication.sid().as_str());
                                refresh_participants(sess, &state);
                                refresh_shares(sess, &state, &frames, &ctx);
                                refresh_videos(sess, &state, &ctx);
                                ctx.request_repaint();
                            }
                            RoomEvent::ParticipantDisconnected(p) => {
                                let identity = p.identity().to_string();
                                sess.mixer.untap_identity(&identity);
                                refresh_participants(sess, &state);
                                refresh_shares(sess, &state, &frames, &ctx);
                                refresh_videos(sess, &state, &ctx);
                                ctx.request_repaint();
                            }
                            RoomEvent::Disconnected { .. } => {
                                // The server dropped us; the room is final.
                                close_session(sess).await;
                                session = None;
                                clear_shares(&state, &frames);
                                camera_on = false;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.listen_only = false;
                                s.participants.clear();
                                s.videos.clear();
                                s.camera_on = false;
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
                        // Cloudflare has no room events: its cameras and
                        // shares are looked at on each poll (ticket #30).
                        if sess.cloudflare.is_some() {
                            refresh_videos(sess, &state, &ctx);
                            refresh_shares(sess, &state, &frames, &ctx);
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
                                // Leaving ends the user's screen share for
                                // everyone: the room closes with its tracks.
                                close_session(sess).await;
                                session = None;
                                clear_shares(&state, &frames);
                                camera_on = false;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.listen_only = false;
                                s.participants.clear();
                                s.videos.clear();
                                s.camera_on = false;
                                s.clear_streams();
                            }
                            VoiceCommand::StartStream { window_id, title, fps } => {
                                start_stream(sess, &state, window_id, title, fps).await;
                            }
                            VoiceCommand::StopStream => {
                                stop_stream(sess, &state).await;
                            }
                            VoiceCommand::Watch { identity } => {
                                start_watch(sess, &state, &watch_frames, &ctx, identity);
                            }
                            VoiceCommand::StopWatching => {
                                sess.watch = None;
                                state.lock().unwrap().watching = None;
                            }
                            VoiceCommand::StartShare(target) => {
                                if let Err(err) = start_share(sess, target).await {
                                    state.lock().unwrap().error =
                                        Some(format!("Could not share screen: {err}"));
                                }
                                refresh_shares(sess, &state, &frames, &ctx);
                            }
                            VoiceCommand::StopShare => {
                                stop_share(sess).await;
                                refresh_shares(sess, &state, &frames, &ctx);
                            }
                            VoiceCommand::SetMuted(m) => {
                                muted = m;
                                apply_mute(sess, m, *ptt_rx.borrow());
                                state.lock().unwrap().muted = m;
                                // Our own "(muted)" marker and the others' view
                                // must follow the press right away.
                                refresh_participants(sess, &state);
                                ctx.request_repaint();
                            }
                            VoiceCommand::SetDeafened(d) => {
                                deafened = d;
                                apply_deafen(sess, d);
                                state.lock().unwrap().deafened = d;
                                ctx.request_repaint();
                            }
                            VoiceCommand::SetCamera(on) => {
                                camera_on = on;
                                set_camera(sess, on, &state, &ctx).await;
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
                                can_publish_video,
                                can_stream,
                                media,
                            } => {
                                // Rejoin: switching to another voice channel
                                // with one click (ticket #52), or moving
                                // between speaker and audience in a stage
                                // channel. Leave the old room, then connect
                                // with the fresh token the server just issued,
                                // so the media server enforces the new publish
                                // permission. The join is not thrown away: one
                                // click moves the user to the new channel.
                                close_session(sess).await;
                                session = None;
                                clear_shares(&state, &frames);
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
                                    can_publish_video,
                                    can_stream,
                                    &volumes,
                                    &state,
                                    &ctx,
                                    url,
                                    token,
                                    display_name,
                                    channel_id,
                                    media,
                                    connect,
                                )
                                .await;
                                // The camera was running before the rejoin:
                                // start it again on the new room.
                                if camera_on {
                                    if let Some(sess) = session.as_mut() {
                                        set_camera(sess, true, &state, &ctx).await;
                                    }
                                    camera_on = state.lock().unwrap().camera_on;
                                }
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
        close_session(sess).await;
    }
}

/// Connects to the media server, publishing the microphone only when the
/// token allows it.
///
/// The display name travels in the token's `name` claim, which the media
/// server applies at join; no metadata update is needed (and the token does
/// not grant one).
///
/// `volumes` are the per-participant receive volumes restored from the last
/// session; they seed the receive mixer so a rejoin keeps the user's choices.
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
    display_name: String,
    volumes: HashMap<String, f32>,
    noise_suppression: bool,
    can_publish: bool,
    media: VoiceMedia,
) -> Result<Session, String> {
    let ns_flag = Arc::new(AtomicBool::new(noise_suppression));

    // The platform audio device module is what plays other people's audio, so
    // it is always created. Its own microphone is only used when the
    // client-side capture pipeline cannot start: recording is initialised
    // lazily, when a track using the device source is published, so keeping
    // this alive does not compete with the client-side capture.
    let audio = PlatformAudio::new().map_err(|e| format!("audio device: {e}"))?;

    let mut mic_track: Option<LocalAudioTrack> = None;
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
        mic_track = Some(mic);
        capture = cap;
    }

    let (room, cloudflare, events) = match media {
        VoiceMedia::LiveKit => {
            let mut options = RoomOptions::default();
            if let Some(mic) = mic_track {
                // The media server only detects active speakers on tracks
                // marked as a microphone; without the source nobody is ever
                // shown as speaking.
                let publish = TrackPublishOptions {
                    source: TrackSource::Microphone,
                    ..Default::default()
                };
                options.publish_tracks = vec![(LocalTrack::Audio(mic), publish)];
            }
            let (room, events) = Room::connect(&url, &token, options)
                .await
                .map_err(|e| format!("{e}"))?;
            (Some(room), None, events)
        }
        // Cloudflare Realtime (ticket #10): the call publishes the microphone
        // through the server's relay and listens to the other members. Room
        // events do not apply; the call keeps the event channel open and
        // silent (see `Session::events`).
        VoiceMedia::Cloudflare(link) => {
            let (events_tx, events) = mpsc::unbounded_channel();
            let mic = mic_track.map(|m| {
                livekit::webrtc::media_stream_track::MediaStreamTrack::from(m.rtc_track())
            });
            let call = CloudflareCall::join(link, mic, display_name, events_tx).await?;
            (None, Some(call), events)
        }
    };

    // Take over playout so each participant's volume can be controlled. If no
    // output device is available, fall back to the platform playout: voice
    // still works, just without per-user volume.
    let mixer = match Mixer::new(&volumes) {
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
        cloudflare,
        events,
        _audio: audio,
        _capture: capture,
        ns_flag,
        level_poll: tokio::time::interval(LEVEL_POLL),
        last_loud: HashMap::new(),
        camera: None,
        videos: BTreeMap::new(),
        volumes,
        mixer,
        share: None,
        viewers: HashMap::new(),
        stream: None,
        watch: None,
    })
}

/// Starts sharing `target`: captures it and publishes the frames as a screen
/// share track. The media server refuses the publish when the token lacks the
/// screen share source (no Stream permission), and the error is returned.
async fn start_share(sess: &mut Session, target: CaptureTarget) -> Result<(), String> {
    if sess.share.is_some() {
        return Err("you are already sharing".into());
    }
    let source = NativeVideoSource::new(screen::initial_resolution(&target), true);
    let capture = screen::start(target, source.clone()).await?;
    let sid = match (sess.cloudflare.as_mut(), sess.room.as_ref()) {
        // Cloudflare: the frames go out on their own connection.
        (Some(call), _) => {
            call.publish_video(cloudflare_source::SCREEN_SHARE, source)
                .await
                .map_err(|e| format!("could not share the screen: {e}"))?;
            None
        }
        (None, Some(room)) => {
            let track =
                LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(source));
            let publish = TrackPublishOptions {
                source: TrackSource::Screenshare,
                ..Default::default()
            };
            let publication = room
                .local_participant()
                .publish_track(LocalTrack::Video(track), publish)
                .await
                .map_err(|e| format!("{e}"))?;
            Some(publication.sid())
        }
        (None, None) => {
            return Err("screen sharing is not available on this voice backend".into());
        }
    };
    let local = sess.room.as_ref().map(|room| room.local_participant());
    let audio = publish_system_audio(
        sess.cloudflare.as_mut(),
        local.as_ref(),
        cloudflare_source::SCREEN_SHARE_AUDIO,
    )
    .await;
    sess.share = Some(Share {
        sid,
        audio,
        _capture: capture,
    });
    Ok(())
}

/// Captures the system audio and publishes it beside a screen share or game
/// stream (ticket #30): a second track on LiveKit, or on Cloudflare its own
/// connection under the `cloudflare_name` source. When there is no system
/// audio monitor, or publishing it fails, the share goes out as video only.
async fn publish_system_audio(
    cloudflare: Option<&mut CloudflareCall>,
    local: Option<&LocalParticipant>,
    cloudflare_name: &str,
) -> Option<OutgoingAudio> {
    let (source, capture) = match start_system_audio_capture() {
        Ok(started) => started,
        Err(err) => {
            tracing::warn!(%err, "sharing without audio");
            return None;
        }
    };
    if let Some(call) = cloudflare {
        return match call.publish_audio(cloudflare_name, source).await {
            Ok(()) => Some(OutgoingAudio {
                sid: None,
                _capture: capture,
            }),
            Err(err) => {
                tracing::warn!(%err, "could not publish the share audio");
                None
            }
        };
    }
    let local = local?;
    let track = LocalAudioTrack::create_audio_track("share_audio", RtcAudioSource::Native(source));
    let options = TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        ..Default::default()
    };
    match local.publish_track(LocalTrack::Audio(track), options).await {
        Ok(publication) => Some(OutgoingAudio {
            sid: Some(publication.sid()),
            _capture: capture,
        }),
        Err(err) => {
            tracing::warn!(%err, "could not publish the share audio");
            None
        }
    }
}

/// Stops the local user's screen share and unpublishes its track, so the
/// viewers see it end.
async fn stop_share(sess: &mut Session) {
    if let Some(share) = sess.share.take() {
        unpublish_video_and_audio(
            sess,
            cloudflare_source::SCREEN_SHARE,
            share.sid.as_ref(),
            share.audio,
        )
        .await;
    }
}

/// Unpublishes a screen share or game stream's video and, when it has one,
/// its audio (ticket #30). Cloudflare unpublishes by source name, LiveKit by
/// track sid.
async fn unpublish_video_and_audio(
    sess: &mut Session,
    cloudflare_name: &str,
    video_sid: Option<&TrackSid>,
    audio: Option<OutgoingAudio>,
) {
    let audio_name = if cloudflare_name == cloudflare_source::SCREEN_SHARE {
        cloudflare_source::SCREEN_SHARE_AUDIO
    } else {
        cloudflare_source::GAME_STREAM_AUDIO
    };
    let audio_sid = audio.as_ref().and_then(|a| a.sid.clone());
    match (sess.cloudflare.as_mut(), sess.room.as_ref()) {
        (Some(call), _) => {
            let _ = call.unpublish(cloudflare_name).await;
            if audio.is_some() {
                let _ = call.unpublish(audio_name).await;
            }
        }
        (None, Some(room)) => {
            let local = room.local_participant();
            if let Some(sid) = video_sid {
                let _ = local.unpublish_track(sid).await;
            }
            if let Some(sid) = audio_sid.as_ref() {
                let _ = local.unpublish_track(sid).await;
            }
        }
        _ => {}
    }
    // Dropping `audio` here stops its capture.
    drop(audio);
}

/// Brings the viewers in line with the room: a decoding task for every
/// screen share in the channel, none for a share that has ended, and the
/// shares list the UI shows. Called on every room event that can change
/// who shares.
fn refresh_shares(
    sess: &mut Session,
    state: &Arc<Mutex<VoiceState>>,
    frames: &Frames,
    ctx: &egui::Context,
) {
    let mut shares = Vec::new();
    let mut live: HashMap<String, String> = HashMap::new();

    let (local, remotes) = match sess.room.as_ref() {
        Some(room) => (Some(room.local_participant()), room.remote_participants()),
        None => (None, HashMap::new()),
    };
    if let Some(local) = local.as_ref().filter(|_| sess.share.is_some()) {
        shares.push(ScreenShare {
            identity: local.identity().to_string(),
            sharer: local.name(),
            is_self: true,
        });
    }
    // Cloudflare (ticket #30): our own share, and the screen and game tracks
    // of the other members.
    if sess.room.is_none() && sess.share.is_some() {
        let sharer = sess
            .cloudflare
            .as_ref()
            .map(|call| call.display_name().to_string())
            .unwrap_or_default();
        shares.push(ScreenShare {
            identity: String::new(),
            sharer,
            is_self: true,
        });
    }
    let cloudflare_shares: Vec<CloudflareVideo> = sess
        .cloudflare
        .as_ref()
        .map(|call| {
            call.remote_videos()
                .into_iter()
                .filter(|video| is_share_track(&video.track_name))
                .collect()
        })
        .unwrap_or_default();
    for video in cloudflare_shares {
        // One viewer per sharer, as on LiveKit: a second track of the same
        // person does not replace the first.
        if live.contains_key(&video.identity) {
            continue;
        }
        let identity = video.identity.clone();
        let sid = video.key.clone();
        let stale = sess
            .viewers
            .get(&identity)
            .is_some_and(|(old, _)| *old != sid);
        if stale {
            if let Some((_, handle)) = sess.viewers.remove(&identity) {
                handle.abort();
            }
        }
        if !sess.viewers.contains_key(&identity) {
            let handle = spawn_viewer(
                video.track,
                identity.clone(),
                Arc::clone(frames),
                ctx.clone(),
            );
            sess.viewers.insert(identity.clone(), (sid.clone(), handle));
        }
        live.insert(identity.clone(), sid);
        shares.push(ScreenShare {
            identity,
            sharer: video.name,
            is_self: false,
        });
    }

    for remote in remotes.values() {
        let identity = remote.identity().to_string();
        for publication in remote.track_publications().values() {
            if publication.source() != TrackSource::Screenshare {
                continue;
            }
            let Some(RemoteTrack::Video(track)) = publication.track() else {
                continue;
            };
            let sid = publication.sid().to_string();
            // A new share from the same person replaces the old viewer.
            let stale = sess
                .viewers
                .get(&identity)
                .is_some_and(|(old, _)| *old != sid);
            if stale {
                if let Some((_, handle)) = sess.viewers.remove(&identity) {
                    handle.abort();
                }
            }
            if !sess.viewers.contains_key(&identity) {
                let handle = spawn_viewer(
                    track.rtc_track(),
                    identity.clone(),
                    Arc::clone(frames),
                    ctx.clone(),
                );
                sess.viewers.insert(identity.clone(), (sid.clone(), handle));
            }
            live.insert(identity.clone(), sid);
            shares.push(ScreenShare {
                identity: identity.clone(),
                sharer: remote.name(),
                is_self: false,
            });
        }
    }

    // Shares that ended: stop decoding and forget the last frame.
    let ended: Vec<String> = sess
        .viewers
        .keys()
        .filter(|identity| !live.contains_key(*identity))
        .cloned()
        .collect();
    for identity in ended {
        if let Some((_, handle)) = sess.viewers.remove(&identity) {
            handle.abort();
        }
        frames.lock().unwrap().remove(&identity);
    }

    let mut s = state.lock().unwrap();
    s.sharing = sess.share.is_some();
    s.screen_shares = shares;
}

/// Decodes one remote screen share into RGBA frames for the UI, keeping only
/// the latest frame per sharer.
fn spawn_viewer(
    track: RtcVideoTrack,
    identity: String,
    frames: Frames,
    ctx: egui::Context,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = NativeVideoStream::new(track);
        while let Some(frame) = stream.next().await {
            let decoded = Arc::new(screen::i420_to_rgba(&frame.buffer.to_i420()));
            frames.lock().unwrap().insert(identity.clone(), decoded);
            ctx.request_repaint();
        }
    })
}

/// Clears the screen share state when the channel is left or lost. The
/// session's viewers are aborted when the session is dropped.
fn clear_shares(state: &Arc<Mutex<VoiceState>>, frames: &Frames) {
    frames.lock().unwrap().clear();
    let mut s = state.lock().unwrap();
    s.sharing = false;
    s.screen_shares.clear();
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
    let device = cpal::default_host()
        .default_input_device()
        .ok_or_else(|| "no microphone input device".to_string())?;
    let (stream, sample_rate, rx) = open_input_stream(&device)?;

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

/// Starts a cpal input stream on `device` that queues mono i16 buffers, and
/// returns it with its sample rate and the queue's receiving end. Prefers
/// 48 kHz mono, the rate the WebRTC audio processing module is built around;
/// otherwise takes the device's own format. The callback reads the actual
/// format and channel count from each buffer, so it serves both.
fn open_input_stream(
    device: &cpal::Device,
) -> Result<(cpal::Stream, u32, mpsc::Receiver<Vec<i16>>), String> {
    let (tx, rx) = mpsc::channel::<Vec<i16>>(CAP_QUEUE);
    let preferred = cpal::StreamConfig {
        channels: 1,
        sample_rate: 48_000,
        buffer_size: cpal::BufferSize::Default,
    };
    let (stream, sample_rate) = match device.build_input_stream_raw(
        preferred,
        cpal::SampleFormat::I16,
        capture_callback(tx.clone(), 1),
        |e| tracing::warn!(%e, "audio capture stream error"),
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
                    |e| tracing::warn!(%e, "audio capture stream error"),
                    None,
                )
                .map_err(|e| format!("input stream: {e}"))?;
            (stream, config.sample_rate())
        }
    };
    stream.play().map_err(|e| format!("audio stream: {e}"))?;
    Ok((stream, sample_rate, rx))
}

/// Finds the system's audio output monitor: the input device that records
/// what the speakers play (PulseAudio and PipeWire expose one per output).
fn system_audio_device() -> Result<cpal::Device, String> {
    let devices = cpal::default_host()
        .input_devices()
        .map_err(|e| format!("audio inputs: {e}"))?;
    for device in devices {
        let is_monitor = device
            .description()
            .is_ok_and(|d| d.name().to_lowercase().contains("monitor"));
        if is_monitor {
            return Ok(device);
        }
    }
    Err("no system audio monitor found (PulseAudio or PipeWire is needed)".into())
}

/// Captures the system's audio output for a screen share or game stream
/// (ticket #30) and returns the source to publish it from, with the
/// [`Capture`] that keeps it running. Errors when there is no monitor, in
/// which case the share goes out as video only.
fn start_system_audio_capture() -> Result<(NativeAudioSource, Capture), String> {
    let device = system_audio_device()?;
    let (stream, sample_rate, rx) = open_input_stream(&device)?;
    // Shared audio is not processed: no noise suppression, echo cancellation
    // or gain control.
    let source = NativeAudioSource::new(
        AudioSourceOptions {
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain_control: false,
        },
        sample_rate,
        1,
        0,
    );
    let task = spawn_capture_task(
        rx,
        source.clone(),
        Arc::new(AtomicBool::new(false)),
        sample_rate,
    );
    Ok((
        source,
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

/// Leave the session's backend: the LiveKit room is closed, or the Cloudflare
/// call's connections are closed and the server is told.
async fn close_session(sess: &mut Session) {
    if let Some(room) = sess.room.as_ref() {
        let _ = room.close().await;
    }
    if let Some(call) = sess.cloudflare.take() {
        call.leave().await;
    }
}

/// Turns the local webcam on or off (ticket #9).
///
/// A camera that cannot be opened (none plugged in, or access denied) only
/// sets [`VoiceState::camera_error`]: the user stays in the call. The media
/// server also refuses the publish when the token lacks the camera source
/// (a member without the Video permission), which is reported the same way.
async fn set_camera(
    sess: &mut Session,
    on: bool,
    state: &Arc<Mutex<VoiceState>>,
    ctx: &egui::Context,
) {
    if !on {
        if let Some(camera) = sess.camera.take() {
            camera.stop.store(true, Ordering::Relaxed);
            match (
                sess.cloudflare.as_mut(),
                sess.room.as_ref(),
                camera.sid.as_ref(),
            ) {
                (Some(call), _, _) => {
                    let _ = call.unpublish(cloudflare_source::CAMERA).await;
                }
                (None, Some(room), Some(sid)) => {
                    let _ = room.local_participant().unpublish_track(sid).await;
                }
                _ => {}
            }
        }
        state.lock().unwrap().camera_on = false;
        refresh_videos(sess, state, ctx);
        ctx.request_repaint();
        return;
    }
    if sess.camera.is_some() {
        return;
    }
    if !state.lock().unwrap().can_publish_video {
        state.lock().unwrap().camera_error =
            Some("Your role does not allow sharing video in this channel.".into());
        ctx.request_repaint();
        return;
    }

    // Open the camera on its own thread: capture blocks, and the camera
    // handle must stay on the thread that opened it.
    let source = NativeVideoSource::new(
        VideoResolution {
            width: CAMERA_WIDTH,
            height: CAMERA_HEIGHT,
        },
        false,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let preview = VoiceVideo {
        // Everyone else's identity is a user id, so this cannot clash.
        identity: "self".into(),
        name: "You".into(),
        frame: Arc::new(Mutex::new(None)),
        is_self: true,
    };
    let (opened_tx, opened_rx) = oneshot::channel();
    {
        let source = source.clone();
        let stop = Arc::clone(&stop);
        let frame = Arc::clone(&preview.frame);
        let ctx = ctx.clone();
        std::thread::spawn(move || capture_camera(source, stop, opened_tx, frame, ctx));
    }
    match opened_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            stop.store(true, Ordering::Relaxed);
            set_camera_error(state, ctx, err);
            return;
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            set_camera_error(state, ctx, "the camera stopped before it started".into());
            return;
        }
    }

    // The camera goes out on the Cloudflare call's own connection, or into
    // the LiveKit room. Either refusal (for example a member without Video)
    // is shown the same way.
    let published = match (sess.cloudflare.as_mut(), sess.room.as_ref()) {
        (Some(call), _) => call
            .publish_video(cloudflare_source::CAMERA, source)
            .await
            .map(|()| None)
            .map_err(|err| format!("the media server refused the camera: {err}")),
        (None, Some(room)) => {
            let track =
                LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(source));
            let publish = TrackPublishOptions {
                source: TrackSource::Camera,
                ..Default::default()
            };
            room.local_participant()
                .publish_track(LocalTrack::Video(track), publish)
                .await
                .map(|publication| Some(publication.sid()))
                .map_err(|err| format!("the media server refused the camera: {err}"))
        }
        (None, None) => Err("video is not available on this voice backend".into()),
    };
    match published {
        Ok(sid) => {
            sess.camera = Some(CameraHandle { stop, sid, preview });
            {
                let mut s = state.lock().unwrap();
                s.camera_on = true;
                s.camera_error = None;
            }
            refresh_videos(sess, state, ctx);
        }
        Err(err) => {
            stop.store(true, Ordering::Relaxed);
            set_camera_error(state, ctx, err);
        }
    }
    ctx.request_repaint();
}

fn set_camera_error(state: &Arc<Mutex<VoiceState>>, ctx: &egui::Context, err: String) {
    {
        let mut s = state.lock().unwrap();
        s.camera_on = false;
        s.camera_error = Some(format!("Could not start the camera: {err}"));
    }
    ctx.request_repaint();
}

/// Puts the webcam in a pixel format `nokhwa` knows.
///
/// A V4L2 camera keeps the format the last program chose. `nokhwa` reads it
/// before choosing its own and gives up on one it does not know, such as H264.
/// Errors are ignored: opening the camera right after reports them.
#[cfg(target_os = "linux")]
fn reset_camera_format(index: usize) {
    use v4l::video::Capture;

    const KNOWN: [&[u8; 4]; 6] = [b"MJPG", b"YUYV", b"NV12", b"GRAY", b"RGB3", b"BGR3"];
    let known = |format: &v4l::Format| KNOWN.contains(&&format.fourcc.repr);

    let Ok(device) = v4l::Device::new(index) else {
        return;
    };
    if device.format().is_ok_and(|format| known(&format)) {
        return;
    }
    for fourcc in KNOWN {
        let wanted = v4l::Format::new(CAMERA_WIDTH, CAMERA_HEIGHT, v4l::FourCC::new(fourcc));
        // The driver answers with what it really set.
        if device.set_format(&wanted).is_ok_and(|set| known(&set)) {
            return;
        }
    }
}

/// The capture thread: opens the webcam, reports whether that worked, then
/// feeds frames into `source`, and into `preview` for the user's own view,
/// until `stop` is set.
fn capture_camera(
    source: NativeVideoSource,
    stop: Arc<AtomicBool>,
    opened: oneshot::Sender<Result<(), String>>,
    preview: Arc<Mutex<Option<LatestFrame>>>,
    ctx: egui::Context,
) {
    let format =
        RequestedFormat::new::<RgbAFormat>(RequestedFormatType::Closest(CameraFormat::new(
            Resolution::new(CAMERA_WIDTH, CAMERA_HEIGHT),
            FrameFormat::MJPEG,
            CAMERA_FPS,
        )));
    #[cfg(target_os = "linux")]
    reset_camera_format(0);
    let mut camera = match Camera::new(CameraIndex::Index(0), format) {
        Ok(camera) => camera,
        Err(err) => {
            let _ = opened.send(Err(format!("no camera found or access denied ({err})")));
            return;
        }
    };
    if let Err(err) = camera.open_stream() {
        let _ = opened.send(Err(format!("the camera would not start ({err})")));
        return;
    }
    let _ = opened.send(Ok(()));

    let mut seq = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let Ok(frame) = camera.frame() else {
            // A missed frame is not fatal: try the next one.
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let Ok(image) = frame.decode_image::<RgbAFormat>() else {
            continue;
        };
        let (width, height) = (image.width(), image.height());
        let rgba = image.into_raw();
        let i420 = rgba_to_i420(&rgba, width, height);
        source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, i420));
        let size = [width as usize, height as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &rgba);
        seq += 1;
        *preview.lock().unwrap() = Some(LatestFrame { seq, image });
        ctx.request_repaint();
    }
    let _ = camera.stop_stream();
}

/// Converts packed RGBA pixels to I420 (BT.601). Chroma is sampled from the
/// top-left pixel of each 2x2 block, which is plenty for a webcam preview.
fn rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> I420Buffer {
    // I420 needs even dimensions; the odd last row and column are dropped.
    let (w, h) = (width & !1, height & !1);
    let mut buffer = I420Buffer::new(w, h);
    let (stride_y, stride_u, stride_v) = buffer.strides();
    let (plane_y, plane_u, plane_v) = buffer.data_mut();
    let px = |x: u32, y: u32| {
        let i = (y as usize * width as usize + x as usize) * 4;
        (rgba[i] as i32, rgba[i + 1] as i32, rgba[i + 2] as i32)
    };
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = px(x, y);
            let luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            plane_y[(y * stride_y + x) as usize] = luma.clamp(0, 255) as u8;
        }
    }
    for cy in 0..h / 2 {
        for cx in 0..w / 2 {
            let (r, g, b) = px(cx * 2, cy * 2);
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            plane_u[(cy * stride_u + cx) as usize] = u.clamp(0, 255) as u8;
            plane_v[(cy * stride_v + cx) as usize] = v.clamp(0, 255) as u8;
        }
    }
    buffer
}

/// Converts a received I420 frame to the RGBA image the UI draws.
fn i420_to_color_image(buffer: &I420Buffer) -> egui::ColorImage {
    let (width, height) = (buffer.width(), buffer.height());
    let (stride_y, stride_u, stride_v) = buffer.strides();
    let (plane_y, plane_u, plane_v) = buffer.data();
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let luma = plane_y[(y * stride_y + x) as usize] as f32 - 16.0;
            let cb = plane_u[((y / 2) * stride_u + x / 2) as usize] as f32 - 128.0;
            let cr = plane_v[((y / 2) * stride_v + x / 2) as usize] as f32 - 128.0;
            let r = 1.164 * luma + 1.596 * cr;
            let g = 1.164 * luma - 0.392 * cb - 0.813 * cr;
            let b = 1.164 * luma + 2.017 * cb;
            rgba.extend_from_slice(&[
                r.clamp(0.0, 255.0) as u8,
                g.clamp(0.0, 255.0) as u8,
                b.clamp(0.0, 255.0) as u8,
                255,
            ]);
        }
    }
    egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba)
}

/// Keeps the grid in step with the remote camera tracks: a reader task per
/// subscribed camera, and none for a camera that was turned off or whose
/// participant left.
fn refresh_videos(sess: &mut Session, state: &Arc<Mutex<VoiceState>>, ctx: &egui::Context) {
    // The subscribed camera track of every remote participant right now.
    let mut wanted: BTreeMap<String, (String, RtcVideoTrack, String)> = BTreeMap::new();
    // Cloudflare (ticket #30): the call's camera tracks.
    if let Some(call) = sess.cloudflare.as_ref() {
        for video in call.remote_videos() {
            if video.track_name == cloudflare_source::CAMERA {
                wanted.insert(video.identity, (video.key, video.track, video.name));
            }
        }
    }
    let remotes = sess
        .room
        .as_ref()
        .map(|r| r.remote_participants())
        .unwrap_or_default();
    for remote in remotes.values() {
        for publication in remote.track_publications().values() {
            if publication.kind() != TrackKind::Video || publication.source() != TrackSource::Camera
            {
                continue;
            }
            if let Some(RemoteTrack::Video(track)) = publication.track() {
                wanted.insert(
                    remote.identity().to_string(),
                    (
                        publication.sid().to_string(),
                        track.rtc_track(),
                        remote.name(),
                    ),
                );
            }
        }
    }

    // Drop readers whose track is gone or was replaced.
    sess.videos.retain(|identity, video| {
        let keep = wanted
            .get(identity)
            .is_some_and(|(sid, _, _)| *sid == video.sid);
        if !keep {
            video.reader.abort();
        }
        keep
    });

    // Start a reader for each new track.
    for (identity, (sid, track, name)) in wanted {
        if sess.videos.contains_key(&identity) {
            continue;
        }
        let frame = Arc::new(Mutex::new(None));
        let view = VoiceVideo {
            identity: identity.clone(),
            name,
            frame: Arc::clone(&frame),
            is_self: false,
        };
        let reader = tokio::spawn(read_video(track, frame, ctx.clone()));
        sess.videos
            .insert(identity, RemoteVideo { sid, view, reader });
    }

    let own = sess.camera.iter().map(|camera| &camera.preview);
    let others = sess.videos.values().map(|video| &video.view);
    let views: Vec<VoiceVideo> = own.chain(others).cloned().collect();
    state.lock().unwrap().videos = views;
}

/// Decodes one remote camera track into its shared frame until it ends.
async fn read_video(
    track: RtcVideoTrack,
    frame: Arc<Mutex<Option<LatestFrame>>>,
    ctx: egui::Context,
) {
    let mut stream = NativeVideoStream::new(track);
    let mut seq = 0u64;
    while let Some(decoded) = stream.next().await {
        let image = i420_to_color_image(&decoded.buffer.to_i420());
        seq += 1;
        *frame.lock().unwrap() = Some(LatestFrame { seq, image });
        ctx.request_repaint();
    }
}

/// Applies the effective local mute to the microphone track.
///
/// The microphone is muted when the user muted manually, or when push-to-talk
/// is on and the bound key is not held (ticket #26).
fn apply_mute(sess: &mut Session, manual_muted: bool, ptt: PttState) {
    let mute = manual_muted || (ptt.enabled && !ptt.pressed);
    if let Some(call) = sess.cloudflare.as_ref() {
        call.set_mic_enabled(!mute);
    }
    let Some(room) = sess.room.as_ref() else {
        return;
    };
    let local = room.local_participant();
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
fn apply_deafen(sess: &mut Session, deafened: bool) {
    if let Some(call) = sess.cloudflare.as_mut() {
        call.set_deafened(deafened);
    }
    let Some(room) = sess.room.as_ref() else {
        return;
    };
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
    if let Some(call) = sess.cloudflare.as_mut() {
        // Cloudflare has no per-track levels here; the member list is what
        // is refreshed about once a second.
        if call.sync_due() {
            if let Err(err) = call.sync().await {
                tracing::warn!(%err, "refreshing the voice member list failed");
            }
        }
        return;
    }
    let Some(room) = sess.room.as_ref() else {
        return;
    };
    let now = Instant::now();

    let local = room.local_participant();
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

    for remote in room.remote_participants().values() {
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

/// The participant list of a Cloudflare call: the local user, then the other
/// members publishing any track. Speaking detection needs per-track levels,
/// which the Cloudflare path does not read, so nobody is shown as speaking.
fn cloudflare_participants(sess: &Session) -> Vec<VoiceParticipant> {
    let Some(call) = sess.cloudflare.as_ref() else {
        return Vec::new();
    };
    let mut participants = vec![VoiceParticipant {
        identity: String::new(),
        name: call.display_name().to_string(),
        speaking: false,
        muted: false,
        is_self: true,
        // The local user's own voice is not attenuated for themselves.
        volume: VOLUME_DEFAULT,
        streaming: sess.stream.is_some(),
    }];
    // A member publishing several tracks (microphone, camera, share) is one
    // row, so each member is listed once.
    let mut listed = std::collections::HashSet::new();
    participants.extend(
        call.members()
            .iter()
            .filter(|member| listed.insert(member.user_id))
            .map(|member| {
                let identity = member.user_id.to_string();
                let volume = sess
                    .volumes
                    .get(&identity)
                    .copied()
                    .unwrap_or(VOLUME_DEFAULT);
                VoiceParticipant {
                    streaming: call.is_streaming(&identity),
                    identity,
                    name: member.display_name.clone(),
                    speaking: false,
                    muted: false,
                    is_self: false,
                    volume,
                }
            }),
    );
    participants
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
    let result = match (sess.cloudflare.as_mut(), sess.room.as_ref()) {
        (Some(call), _) => share_window_cloudflare(call, window_id, fps).await,
        (None, Some(room)) => share_window(room.local_participant(), window_id, fps).await,
        (None, None) => Err("Streaming is not available on this voice backend.".into()),
    };
    match result {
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

/// Captures the window and publishes it as a screen share, with the system
/// audio as a second track (ticket #30).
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
    let audio =
        publish_system_audio(None, Some(&local), cloudflare_source::GAME_STREAM_AUDIO).await;
    Ok(OutgoingStream {
        sid: Some(publication.sid()),
        audio,
        _capture: capture,
    })
}

/// Captures the window and publishes it on the Cloudflare call as a game
/// stream (ticket #30), with the system audio on its own connection.
async fn share_window_cloudflare(
    call: &mut CloudflareCall,
    window_id: u32,
    fps: u32,
) -> Result<OutgoingStream, String> {
    let (source, capture) = stream::start_capture(window_id, fps)?;
    call.publish_video(cloudflare_source::GAME_STREAM, source)
        .await
        .map_err(|e| format!("could not share the stream: {e}"))?;
    let audio =
        publish_system_audio(Some(&mut *call), None, cloudflare_source::GAME_STREAM_AUDIO).await;
    Ok(OutgoingStream {
        sid: None,
        audio,
        _capture: capture,
    })
}

/// Stops the local game stream, if one is running.
async fn stop_stream(sess: &mut Session, state: &Arc<Mutex<VoiceState>>) {
    if let Some(outgoing) = sess.stream.take() {
        unpublish_video_and_audio(
            sess,
            cloudflare_source::GAME_STREAM,
            outgoing.sid.as_ref(),
            outgoing.audio,
        )
        .await;
    }
    state.lock().unwrap().streaming = None;
}

/// Whether the participant with this identity currently shares a screen.
fn is_streaming(sess: &Session, identity: &str) -> bool {
    if let Some(call) = sess.cloudflare.as_ref() {
        return call.is_streaming(identity);
    }
    let remotes = sess
        .room
        .as_ref()
        .map(|r| r.remote_participants())
        .unwrap_or_default();
    remotes.into_values().any(|remote| {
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
    // Cloudflare (ticket #30): the stream is one of the call's share tracks.
    let mut video: Option<RtcVideoTrack> = sess.cloudflare.as_ref().and_then(|call| {
        call.remote_videos()
            .into_iter()
            .find(|v| v.identity == identity && is_share_track(&v.track_name))
            .map(|v| v.track)
    });
    let remotes = sess
        .room
        .as_ref()
        .map(|r| r.remote_participants())
        .unwrap_or_default();
    for remote in remotes.into_values() {
        if remote.identity().to_string() != identity {
            continue;
        }
        for publication in remote.track_publications().into_values() {
            if publication.source() != TrackSource::Screenshare {
                continue;
            }
            if let Some(RemoteTrack::Video(track)) = publication.track() {
                video = Some(track.rtc_track());
            }
        }
    }
    let Some(track) = video else {
        state.lock().unwrap().stream_error = Some("That stream is not live yet.".into());
        return;
    };
    let task = tokio::spawn(stream::show_stream(track, Arc::clone(frames), ctx.clone()));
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
    let Some(room) = sess.room.as_ref() else {
        // Cloudflare: the call's member list is all there is to show.
        let participants = cloudflare_participants(sess);
        let mut state = state.lock().unwrap();
        let changed = state.participants != participants;
        state.participants = participants;
        return changed;
    };
    let mut participants = Vec::new();
    let loud = |identity: ParticipantIdentity| {
        sess.last_loud
            .get(&identity)
            .is_some_and(|at| at.elapsed() < SPEAKING_HOLD)
    };

    let local = room.local_participant();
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
        // The local user's own voice is not attenuated for themselves.
        volume: VOLUME_DEFAULT,
    });

    for remote in room.remote_participants().values() {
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
            streaming: remote
                .track_publications()
                .values()
                .any(|p| p.source() == TrackSource::Screenshare),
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

    /// A solid colour survives the trip camera -> I420 -> the UI's RGBA
    /// image, within the rounding of the colour conversion (ticket #9).
    #[test]
    fn camera_frame_colours_survive_the_round_trip() {
        for colour in [[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [128, 128, 128]] {
            let rgba: Vec<u8> = (0..64 * 48)
                .flat_map(|_| [colour[0], colour[1], colour[2], 255])
                .collect();
            let i420 = rgba_to_i420(&rgba, 64, 48);
            let image = i420_to_color_image(&i420);
            assert_eq!(image.resolution(), [64, 48]);
            let pixel = image.as_raw()[(10 * 64 + 10) * 4..][..4].to_vec();
            for (got, want) in [pixel[0], pixel[1], pixel[2]].into_iter().zip(colour) {
                assert!(
                    (got as i32 - want as i32).abs() <= 6,
                    "colour {colour:?} came back as {:?}",
                    [pixel[0], pixel[1], pixel[2]]
                );
            }
        }
    }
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

    fn remote(name: &str) -> VoiceParticipant {
        VoiceParticipant {
            identity: format!("id-{name}"),
            name: name.to_string(),
            speaking: false,
            muted: false,
            is_self: false,
            streaming: false,
            volume: VOLUME_DEFAULT,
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
            false,
            &HashMap::new(),
            &state,
            &ctx,
            "wss://new.example".to_string(),
            "token-for-the-new-channel".to_string(),
            "me".to_string(),
            new_channel,
            VoiceMedia::LiveKit,
            |url, token, _display_name, _volumes, _noise_suppression, _can_publish, _media| {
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

    /// A failed join leaves no listen-only state behind (ticket #54).
    #[test]
    fn listen_only_flag_is_cleared_when_the_join_fails() {
        let mut state = VoiceState {
            status: VoiceStatus::Connected,
            channel_id: Some(uuid::Uuid::new_v4()),
            listen_only: true,
            ..Default::default()
        };
        state.fail_join("no route".into());
        assert!(!state.listen_only);
        assert_eq!(state.status, VoiceStatus::Disconnected);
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
