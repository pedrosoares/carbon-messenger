//! Game streaming (ticket #29): the streamer picks a running game's window and
//! sends it into the voice room at 30 or 60 frames per second; viewers see it
//! in the call panel.
//!
//! Window capture is implemented for X11, which includes XWayland: X11 games
//! and Proton titles on a Wayland desktop. A native Wayland window cannot be
//! listed or captured by the app, so it does not appear in the picker. Windows
//! has no capture backend yet; the picker says so.
//!
//! The stream carries the computer's audio output as a second track (ticket
//! #30), captured from the system audio monitor (PulseAudio or PipeWire).
//! Without a monitor the stream goes out as video only. The monitor records
//! everything the computer plays, so voices of the call can reach viewers too
//! when they play through the same output; the streamer is told that in the
//! dialog.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use livekit::webrtc::native::yuv_helper;
use livekit::webrtc::video_frame::native::VideoFrameBufferExt;
use livekit::webrtc::video_frame::{
    I420Buffer, VideoBuffer, VideoFormatType, VideoFrame, VideoRotation,
};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::VideoResolution;
use livekit::webrtc::video_stream::native::NativeVideoStream;
use livekit::webrtc::video_track::RtcVideoTrack;

/// The frame rates a streamer may choose.
pub const FRAME_RATES: [u32; 2] = [30, 60];

/// Shown to the streamer: the stream carries this computer's audio output (its
/// system audio monitor), so viewers hear whatever it plays. Without a monitor
/// the stream goes out as video only.
pub const SHARE_AUDIO_NOTE: &str =
    "Viewers hear this computer's audio output along with the video. Without an audio monitor the stream is video only.";

/// Shown where window capture has no backend.
#[cfg(not(target_os = "linux"))]
const NO_WINDOW_CAPTURE: &str =
    "Window capture is not available on this system yet. It works on Linux (X11 and XWayland).";

/// The rate a stream is encoded at: enough bits for smooth motion at the
/// chosen frame rate.
pub fn max_bitrate(fps: u32) -> u64 {
    if fps >= 60 {
        9_000_000
    } else {
        6_000_000
    }
}

/// A window the streamer can pick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// The platform's window id.
    pub id: u32,
    pub title: String,
}

/// One captured picture, as pixels in the platform's 32-bit layout.
struct RawFrame {
    width: u32,
    height: u32,
    /// Bytes per row of `pixels`.
    stride: usize,
    /// Blue, green, red, unused per pixel (X11's ZPixmap layout).
    pixels: Vec<u8>,
}

/// Stops a running capture when dropped. The capture thread notices within
/// one frame.
pub struct CaptureHandle {
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl CaptureHandle {
    /// Why the capture stopped on its own (the window closed or was hidden),
    /// if it did.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The windows the streamer can pick from. Errors when the platform cannot
/// list windows.
pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
    platform::list_windows()
}

/// Starts capturing `window` at `fps` frames per second and feeding the frames
/// into the returned video source, which is then published as a screen share.
pub fn start_capture(window: u32, fps: u32) -> Result<(NativeVideoSource, CaptureHandle), String> {
    let mut grabber = platform::Grabber::open(window)?;
    let first = grabber.grab()?;
    let source = NativeVideoSource::new(
        VideoResolution {
            width: first.width & !1,
            height: first.height & !1,
        },
        true,
    );
    let stop = Arc::new(AtomicBool::new(false));
    let error = Arc::new(Mutex::new(None));
    let handle = CaptureHandle {
        stop: stop.clone(),
        error: error.clone(),
    };
    let thread_source = source.clone();
    thread::Builder::new()
        .name("game-capture".into())
        .spawn(move || {
            capture_loop(grabber, first, thread_source, fps, &stop, &error);
        })
        .map_err(|e| format!("could not start the capture thread: {e}"))?;
    Ok((source, handle))
}

/// Grabs and pushes frames at the requested rate until stopped or until the
/// window cannot be captured any more.
fn capture_loop(
    mut grabber: platform::Grabber,
    first: RawFrame,
    source: NativeVideoSource,
    fps: u32,
    stop: &AtomicBool,
    error: &Mutex<Option<String>>,
) {
    let period = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let started = Instant::now();
    let mut next = Instant::now();
    let mut pending = Some(first);
    while !stop.load(Ordering::Relaxed) {
        let frame = match pending.take() {
            Some(frame) => Ok(frame),
            None => grabber.grab(),
        };
        match frame {
            Ok(raw) => push_frame(&source, &raw, started),
            Err(err) => {
                *error.lock().unwrap() = Some(err);
                break;
            }
        }
        // Pace the frames: sleep until the next slot, or start over from now
        // when a frame took longer than the slot.
        next += period;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

/// Converts one captured picture to I420 (what the video encoder takes) and
/// hands it to the source. Odd sizes lose their last row and column.
fn push_frame(source: &NativeVideoSource, raw: &RawFrame, started: Instant) {
    let width = raw.width & !1;
    let height = raw.height & !1;
    if width == 0 || height == 0 {
        return;
    }
    let mut buffer = I420Buffer::new(width, height);
    let (stride_y, stride_u, stride_v) = buffer.strides();
    let (y, u, v) = buffer.data_mut();
    yuv_helper::argb_to_i420(
        &raw.pixels,
        raw.stride as u32,
        y,
        stride_y,
        u,
        stride_u,
        v,
        stride_v,
        width as i32,
        height as i32,
    );
    let mut frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
    frame.timestamp_us = started.elapsed().as_micros() as i64;
    source.capture_frame(&frame);
}

/// One picture of a stream being watched. `seq` changes with every frame, so
/// the UI knows when to upload a new texture.
pub struct WatchedFrame {
    pub seq: u64,
    pub image: Arc<egui::ColorImage>,
}

/// Where the newest frame of the stream being watched is left for the UI.
pub type FrameSlot = Arc<Mutex<Option<WatchedFrame>>>;

/// Decodes the frames of a remote screen share into `slot` until the track
/// ends. The task is aborted when the viewer stops watching.
pub async fn show_stream(track: RtcVideoTrack, slot: FrameSlot, ctx: egui::Context) {
    let mut stream = NativeVideoStream::new(track);
    let mut seq = 0u64;
    while let Some(frame) = stream.next().await {
        let i420 = frame.buffer.to_i420();
        let (width, height) = (i420.width(), i420.height());
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        // libwebrtc's ABGR is R, G, B, A in memory: egui's RGBA layout.
        i420.to_argb(
            VideoFormatType::ABGR,
            &mut rgba,
            width * 4,
            width as i32,
            height as i32,
        );
        let image =
            egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
        seq += 1;
        *slot.lock().unwrap() = Some(WatchedFrame {
            seq,
            image: Arc::new(image),
        });
        ctx.request_repaint();
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{RawFrame, WindowInfo};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat};
    use x11rb::rust_connection::RustConnection;

    fn err<E: std::fmt::Display>(e: E) -> String {
        e.to_string()
    }

    fn connect() -> Result<(RustConnection, usize), String> {
        x11rb::connect(None).map_err(|e| format!("No X display to capture from ({e})."))
    }

    fn intern(conn: &RustConnection, name: &str) -> Result<u32, String> {
        Ok(conn
            .intern_atom(false, name.as_bytes())
            .map_err(err)?
            .reply()
            .map_err(err)?
            .atom)
    }

    /// The title of one window: its UTF-8 `_NET_WM_NAME`, else `WM_NAME`.
    fn title_of(conn: &RustConnection, id: u32, net_name: u32, utf8: u32) -> Option<String> {
        let reply = conn
            .get_property(false, id, net_name, utf8, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        if !reply.value.is_empty() {
            return Some(String::from_utf8_lossy(&reply.value).into_owned());
        }
        let reply = conn
            .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        Some(String::from_utf8_lossy(&reply.value).into_owned())
    }

    pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
        let (conn, screen) = connect()?;
        let root = conn.setup().roots[screen].root;
        let client_list = intern(&conn, "_NET_CLIENT_LIST")?;
        let net_name = intern(&conn, "_NET_WM_NAME")?;
        let utf8 = intern(&conn, "UTF8_STRING")?;
        // The window manager keeps the list of top-level windows on the root.
        let reply = conn
            .get_property(false, root, client_list, AtomEnum::WINDOW, 0, u32::MAX)
            .map_err(err)?
            .reply()
            .map_err(err)?;
        let mut windows = Vec::new();
        for id in reply.value32().into_iter().flatten() {
            let title = title_of(&conn, id, net_name, utf8).unwrap_or_default();
            if !title.is_empty() {
                windows.push(WindowInfo { id, title });
            }
        }
        Ok(windows)
    }

    /// The size of a drawable and whether it has pixels (depth 0 means an
    /// InputOnly window, which has no contents to read).
    fn size_of(conn: &RustConnection, drawable: u32) -> Result<(u16, u16, u8), String> {
        let g = conn
            .get_geometry(drawable)
            .map_err(err)?
            .reply()
            .map_err(err)?;
        Ok((g.width, g.height, g.depth))
    }

    /// The drawable whose pixels are the window's contents. A window manager
    /// hands out the frame it reparents the application into, but OpenGL
    /// (GLX) draws into a child of that frame, which is empty when read
    /// through the frame. So descend into the topmost child that covers the
    /// same area, as long as there is one.
    fn content_drawable(conn: &RustConnection, window: u32) -> Result<u32, String> {
        let mut current = window;
        for _ in 0..8 {
            let (w, h, _) = size_of(conn, current)?;
            let tree = conn
                .query_tree(current)
                .map_err(err)?
                .reply()
                .map_err(err)?;
            let mut next = None;
            for child in tree.children.into_iter().rev() {
                let (cw, ch, depth) = size_of(conn, child)?;
                if depth != 0 && cw == w && ch == h {
                    next = Some(child);
                    break;
                }
            }
            match next {
                Some(child) => current = child,
                None => break,
            }
        }
        Ok(current)
    }

    pub struct Grabber {
        conn: RustConnection,
        /// The drawable the pixels are read from.
        drawable: u32,
    }

    impl Grabber {
        pub fn open(window: u32) -> Result<Self, String> {
            let (conn, _) = connect()?;
            let drawable = content_drawable(&conn, window)?;
            Ok(Self { conn, drawable })
        }

        /// The window's current contents.
        pub fn grab(&mut self) -> Result<RawFrame, String> {
            let (w, h, _) = size_of(&self.conn, self.drawable)?;
            let image = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.drawable, 0, 0, w, h, u32::MAX)
                .map_err(err)?
                .reply()
                .map_err(err)?;
            // Colour windows store 32 bits per pixel; anything else is not
            // laid out the way the converter reads it.
            let stride = usize::from(w) * 4;
            if !(image.depth == 24 || image.depth == 32)
                || image.data.len() < stride * usize::from(h)
            {
                return Err("The window uses a pixel format that cannot be streamed.".into());
            }
            Ok(RawFrame {
                width: u32::from(w),
                height: u32::from(h),
                stride,
                pixels: image.data,
            })
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::{RawFrame, WindowInfo, NO_WINDOW_CAPTURE};

    pub fn list_windows() -> Result<Vec<WindowInfo>, String> {
        Err(NO_WINDOW_CAPTURE.into())
    }

    pub struct Grabber;

    impl Grabber {
        pub fn open(_window: u32) -> Result<Self, String> {
            Err(NO_WINDOW_CAPTURE.into())
        }

        pub fn grab(&mut self) -> Result<RawFrame, String> {
            Err(NO_WINDOW_CAPTURE.into())
        }
    }
}
