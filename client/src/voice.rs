//! Voice channels: connects to the media server (the self-hosted LiveKit
//! backend, chosen by the server's configuration) and keeps the state the UI
//! shows: who is connected, who is speaking, and the local mute/deafen flags.
//!
//! The LiveKit room runs on a background Tokio task. The UI thread only sends
//! [`VoiceCommand`]s and reads the shared [`VoiceState`], so it never blocks
//! on the network or on audio.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::prelude::*;
use livekit::webrtc::stats::RtcStats;
use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use livekit::PlatformAudio;
use nokhwa::pixel_format::RgbAFormat;
use nokhwa::utils::{
    CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
};
use nokhwa::Camera;
use tokio::sync::{mpsc, oneshot, watch};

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

/// What the UI shows for one participant in a voice channel.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceParticipant {
    pub name: String,
    pub speaking: bool,
    /// True when the participant's microphone is muted on the server side.
    pub muted: bool,
    pub is_self: bool,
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
    /// Live webcam video from the other participants, for the grid.
    pub videos: Vec<VoiceVideo>,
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
        can_publish: bool,
        can_publish_video: bool,
    },
    Leave,
    SetMuted(bool),
    SetDeafened(bool),
    /// Turn the local webcam on or off (ticket #9).
    SetCamera(bool),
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
        can_publish_video: bool,
    ) {
        let _ = self.tx.send(VoiceCommand::Join {
            url,
            token,
            display_name,
            channel_id,
            can_publish,
            can_publish_video,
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

    /// Turns the local webcam on or off (ticket #9).
    pub fn set_camera(&self, on: bool) {
        let _ = self.tx.send(VoiceCommand::SetCamera(on));
    }
}

/// A running local webcam capture (ticket #9).
struct CameraHandle {
    /// Set to true to stop the capture thread and close the camera.
    stop: Arc<AtomicBool>,
    /// The published track's SID, used to unpublish when the camera turns off.
    sid: TrackSid,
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
    /// The running webcam capture, if the camera is on.
    camera: Option<CameraHandle>,
    /// Live video from remote participants, keyed by identity.
    videos: BTreeMap<String, RemoteVideo>,
}

/// One remote participant's subscribed camera track and the task that
/// decodes its frames.
struct RemoteVideo {
    /// The track this entry reads; a new track (republished) gets a new entry.
    sid: TrackSid,
    view: VoiceVideo,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Session {
    /// Leaving or losing the room stops the camera thread and the readers of
    /// remote video, so nothing keeps running for a call that is over.
    fn drop(&mut self) {
        if let Some(camera) = &self.camera {
            camera.stop.store(true, Ordering::Relaxed);
        }
        for video in self.videos.values() {
            video.reader.abort();
        }
    }
}

/// Connect to the media server with a freshly issued token and wire the new
/// session into the shared state.
///
/// Shared by the first join and a rejoin: when a member's role in a stage
/// channel changes (invited on stage, or moved back to the audience), the UI
/// asks for a new token and rejoins, so the media server enforces the new
/// publish permission. Re-applying the mute/deafen flags keeps the user's
/// choice across the reconnect.
#[allow(clippy::too_many_arguments)]
async fn do_join(
    session: &mut Option<Session>,
    muted: bool,
    deafened: bool,
    ptt: PttState,
    can_publish: bool,
    can_publish_video: bool,
    state: &Arc<Mutex<VoiceState>>,
    ctx: &egui::Context,
    url: &str,
    token: &str,
    display_name: &str,
    channel_id: uuid::Uuid,
) {
    {
        let mut s = state.lock().unwrap();
        s.status = VoiceStatus::Connecting;
        s.error = None;
        s.can_publish_video = can_publish_video;
        s.camera_error = None;
    }
    ctx.request_repaint();
    match connect(url, token, display_name, can_publish).await {
        Ok(sess) => {
            *session = Some(sess);
            {
                let mut s = state.lock().unwrap();
                s.status = VoiceStatus::Connected;
                s.channel_id = Some(channel_id);
                s.muted = muted;
                s.deafened = deafened;
                // A fresh connection has no camera running yet.
                s.camera_on = false;
                s.videos.clear();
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
            s.status = VoiceStatus::Disconnected;
            s.channel_id = None;
            s.participants.clear();
            s.videos.clear();
            s.error = Some(format!("Could not connect: {err}"));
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
    // Whether the user wants the webcam on; re-applied after a rejoin.
    let mut camera_on = false;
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
                        can_publish_video,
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
                            can_publish_video,
                            &state,
                            &ctx,
                            &url,
                            &token,
                            &display_name,
                            channel_id,
                        )
                        .await;
                    }
                    VoiceCommand::Leave => {}
                    VoiceCommand::SetMuted(m) => muted = m,
                    VoiceCommand::SetDeafened(d) => deafened = d,
                    VoiceCommand::SetCamera(on) => camera_on = on,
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
                            | RoomEvent::TrackUnsubscribed { .. }
                            | RoomEvent::ActiveSpeakersChanged { .. } => {
                                refresh_participants(sess, &state);
                                refresh_videos(sess, &state, &ctx);
                                ctx.request_repaint();
                                // A track published while deafened must start
                                // disabled.
                                apply_deafen(&sess.room, deafened);
                            }
                            RoomEvent::Disconnected { .. } => {
                                // The server dropped us; the room is final.
                                let _ = sess.room.close().await;
                                session = None;
                                camera_on = false;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.participants.clear();
                                s.videos.clear();
                                s.camera_on = false;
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
                                camera_on = false;
                                let mut s = state.lock().unwrap();
                                s.status = VoiceStatus::Disconnected;
                                s.channel_id = None;
                                s.participants.clear();
                                s.videos.clear();
                                s.camera_on = false;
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
                            VoiceCommand::SetCamera(on) => {
                                camera_on = on;
                                set_camera(sess, on, &state, &ctx).await;
                            }
                            VoiceCommand::Join {
                                url,
                                token,
                                display_name,
                                channel_id,
                                can_publish,
                                can_publish_video,
                            } => {
                                // Rejoin (e.g. moved between speaker and
                                // audience in a stage channel): leave the old
                                // room, then connect with the fresh token the
                                // server just issued, so the media server
                                // enforces the new publish permission.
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
                                    can_publish_video,
                                    &state,
                                    &ctx,
                                    &url,
                                    &token,
                                    &display_name,
                                    channel_id,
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
    url: &str,
    token: &str,
    _display_name: &str,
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

    let (room, events) = Room::connect(url, token, options)
        .await
        .map_err(|e| format!("{e}"))?;

    Ok(Session {
        room,
        events,
        _audio: audio,
        level_poll: tokio::time::interval(LEVEL_POLL),
        last_loud: HashMap::new(),
        camera: None,
        videos: BTreeMap::new(),
    })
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
            let _ = sess
                .room
                .local_participant()
                .unpublish_track(&camera.sid)
                .await;
        }
        let mut s = state.lock().unwrap();
        s.camera_on = false;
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
    let (opened_tx, opened_rx) = oneshot::channel();
    {
        let source = source.clone();
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || capture_camera(source, stop, opened_tx));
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

    let track = LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(source));
    let publish = TrackPublishOptions {
        source: TrackSource::Camera,
        ..Default::default()
    };
    match sess
        .room
        .local_participant()
        .publish_track(LocalTrack::Video(track), publish)
        .await
    {
        Ok(publication) => {
            sess.camera = Some(CameraHandle {
                stop,
                sid: publication.sid(),
            });
            let mut s = state.lock().unwrap();
            s.camera_on = true;
            s.camera_error = None;
        }
        Err(err) => {
            stop.store(true, Ordering::Relaxed);
            set_camera_error(
                state,
                ctx,
                format!("the media server refused the camera: {err}"),
            );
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

/// The capture thread: opens the webcam, reports whether that worked, then
/// feeds frames into `source` until `stop` is set.
fn capture_camera(
    source: NativeVideoSource,
    stop: Arc<AtomicBool>,
    opened: oneshot::Sender<Result<(), String>>,
) {
    let format =
        RequestedFormat::new::<RgbAFormat>(RequestedFormatType::Closest(CameraFormat::new(
            Resolution::new(CAMERA_WIDTH, CAMERA_HEIGHT),
            FrameFormat::MJPEG,
            CAMERA_FPS,
        )));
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
        let i420 = rgba_to_i420(&image.into_raw(), width, height);
        source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, i420));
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
    let mut wanted: BTreeMap<String, (TrackSid, RemoteVideoTrack, String)> = BTreeMap::new();
    for remote in sess.room.remote_participants().values() {
        for publication in remote.track_publications().values() {
            if publication.kind() != TrackKind::Video || publication.source() != TrackSource::Camera
            {
                continue;
            }
            if let Some(RemoteTrack::Video(track)) = publication.track() {
                wanted.insert(
                    remote.identity().to_string(),
                    (publication.sid(), track, remote.name()),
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
        };
        let reader = tokio::spawn(read_video(track, frame, ctx.clone()));
        sess.videos
            .insert(identity, RemoteVideo { sid, view, reader });
    }

    let views: Vec<VoiceVideo> = sess.videos.values().map(|v| v.view.clone()).collect();
    state.lock().unwrap().videos = views;
}

/// Decodes one remote camera track into its shared frame until it ends.
async fn read_video(
    track: RemoteVideoTrack,
    frame: Arc<Mutex<Option<LatestFrame>>>,
    ctx: egui::Context,
) {
    let mut stream = NativeVideoStream::new(track.rtc_track());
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
}
