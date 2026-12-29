//! Screen sharing (ticket #28): lists the screens and windows a user can
//! share, captures the chosen one and turns the pixels into video frames for
//! the media server; and converts frames received from others into RGBA for
//! the viewer window.
//!
//! Capture runs on its own thread so the voice task never waits on the
//! screen. Linux (X11) captures with `GetImage`. Wayland sessions have no
//! direct capture path: they need the desktop's screen capture portal, which
//! is not wired up yet, so the list is empty there and starting a share
//! reports why.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use livekit::webrtc::video_frame::{I420Buffer, VideoBuffer, VideoFrame, VideoRotation};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::VideoResolution;

/// Time between two captured frames. About 12 frames a second keeps the
/// capture cheap while text on screen stays readable.
const FRAME_INTERVAL: Duration = Duration::from_millis(1000 / 12);

/// One thing a user can share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    /// The whole screen (the X root window).
    Screen { name: String },
    /// One top-level window, by its X window id.
    Window { id: u32, title: String },
}

impl CaptureTarget {
    /// The name shown in the picker.
    pub fn label(&self) -> String {
        match self {
            CaptureTarget::Screen { name } => format!("Screen: {name}"),
            CaptureTarget::Window { title, .. } => format!("Window: {title}"),
        }
    }
}

/// One decoded frame of a shared screen, ready for an egui texture.
#[derive(Debug)]
pub struct ShareFrame {
    pub width: u32,
    pub height: u32,
    /// Row-major RGBA, 4 bytes per pixel.
    pub rgba: Vec<u8>,
}

/// A running capture. Dropping it stops the capture thread.
pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Whether this session runs on Wayland. X11 capture cannot see native
/// Wayland windows (XWayland shows black for them), so sharing is refused
/// there until the desktop portal path exists.
pub fn is_wayland() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// The screens and windows the user may share right now.
pub fn list_targets() -> Result<Vec<CaptureTarget>, String> {
    if is_wayland() {
        return Err(WAYLAND_UNSUPPORTED.into());
    }
    imp::list_targets().map_err(|e| e.to_string())
}

/// Shown when a share is attempted in a Wayland session without XWayland.
pub const WAYLAND_UNSUPPORTED: &str =
    "Screen sharing on Wayland needs the desktop's screen capture portal, which is not supported yet.";

/// Starts capturing `target` and feeding its frames into `source`.
pub fn start(target: CaptureTarget, source: NativeVideoSource) -> Result<ScreenCapture, String> {
    if is_wayland() {
        return Err(WAYLAND_UNSUPPORTED.into());
    }
    let stop = Arc::new(AtomicBool::new(false));
    imp::start(target, source, Arc::clone(&stop)).map_err(|e| e.to_string())?;
    Ok(ScreenCapture { stop })
}

/// Converts a BGRX (little-endian 32-bit, as X11 returns) image into an I420
/// buffer. `stride` is the byte length of one row in `bgrx`.
pub fn bgrx_to_i420(bgrx: &[u8], width: u32, height: u32, stride: usize) -> I420Buffer {
    let (w, h) = (width as usize, height as usize);
    let mut buf = I420Buffer::new(width, height);
    let (y_stride, u_stride, v_stride) = buf.strides();
    let (cw, ch) = (buf.chroma_width() as usize, buf.chroma_height() as usize);
    let (y_stride, u_stride, v_stride) = (y_stride as usize, u_stride as usize, v_stride as usize);
    let (y_plane, u_plane, v_plane) = buf.data_mut();

    for row in 0..h {
        for col in 0..w {
            let i = row * stride + col * 4;
            let (b, g, r) = (bgrx[i] as i32, bgrx[i + 1] as i32, bgrx[i + 2] as i32);
            y_plane[row * y_stride + col] = clamp_u8(((66 * r + 129 * g + 25 * b + 128) >> 8) + 16);
        }
    }
    // Chroma is sampled once per 2x2 block, from its top-left pixel.
    for cy in 0..ch {
        for cx in 0..cw {
            let x = (cx * 2).min(w - 1);
            let y = (cy * 2).min(h - 1);
            let i = y * stride + x * 4;
            let (b, g, r) = (bgrx[i] as i32, bgrx[i + 1] as i32, bgrx[i + 2] as i32);
            u_plane[cy * u_stride + cx] = clamp_u8(((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128);
            v_plane[cy * v_stride + cx] = clamp_u8(((112 * r - 94 * g - 18 * b + 128) >> 8) + 128);
        }
    }
    buf
}

/// Converts an I420 frame received from the media server into RGBA.
pub fn i420_to_rgba(buf: &I420Buffer) -> ShareFrame {
    let (w, h) = (buf.width() as usize, buf.height() as usize);
    let (ys, us, vs) = buf.strides();
    let (ys, us, vs) = (ys as usize, us as usize, vs as usize);
    let (y_plane, u_plane, v_plane) = buf.data();
    let mut rgba = vec![255u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let c = y_plane[row * ys + col] as i32 - 16;
            let ci = (row / 2) * us + col / 2;
            let d = u_plane[ci] as i32 - 128;
            let e = v_plane[(row / 2) * vs + col / 2] as i32 - 128;
            let o = (row * w + col) * 4;
            rgba[o] = clamp_u8((298 * c + 409 * e + 128) >> 8);
            rgba[o + 1] = clamp_u8((298 * c - 100 * d - 208 * e + 128) >> 8);
            rgba[o + 2] = clamp_u8((298 * c + 516 * d + 128) >> 8);
        }
    }
    ShareFrame {
        width: w as u32,
        height: h as u32,
        rgba,
    }
}

fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Pushes one captured image into the video source.
fn push_frame(source: &NativeVideoSource, bgrx: &[u8], width: u32, height: u32) {
    let stride = width as usize * 4;
    let buffer = bgrx_to_i420(bgrx, width, height, stride);
    let frame = VideoFrame::new(VideoRotation::VideoRotation0, buffer);
    source.capture_frame(&frame);
}

/// The capture thread body: grab, convert and push until stopped or until
/// the captured window goes away.
fn capture_loop<G>(source: NativeVideoSource, stop: Arc<AtomicBool>, mut grab: G)
where
    G: FnMut() -> Result<Option<(Vec<u8>, u32, u32)>, String>,
{
    while !stop.load(Ordering::Relaxed) {
        let started = std::time::Instant::now();
        match grab() {
            Ok(Some((bgrx, w, h))) => {
                if w > 0 && h > 0 && bgrx.len() >= (w as usize) * (h as usize) * 4 {
                    push_frame(&source, &bgrx, w, h);
                }
            }
            // The captured window closed: the share ends.
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(%err, "screen capture failed; the share ends");
                break;
            }
        }
        let spent = started.elapsed();
        if spent < FRAME_INTERVAL {
            std::thread::sleep(FRAME_INTERVAL - spent);
        }
    }
}

/// Starts the source's resolution at the target's current size.
pub fn initial_resolution(target: &CaptureTarget) -> VideoResolution {
    let (width, height) = imp::size_of(target).unwrap_or((1280, 720));
    VideoResolution { width, height }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::error::Error;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, MapState};
    use x11rb::rust_connection::RustConnection;

    type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

    fn connect() -> Result<(RustConnection, usize)> {
        Ok(RustConnection::connect(None)?)
    }

    pub fn list_targets() -> Result<Vec<CaptureTarget>> {
        let (conn, screen_num) = connect()?;
        let root = conn.setup().roots[screen_num].root;
        let mut targets = vec![CaptureTarget::Screen {
            name: "Entire screen".into(),
        }];

        let net_wm_name = conn.intern_atom(false, b"_NET_WM_NAME")?.reply()?.atom;
        let utf8 = conn.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
        for win in conn.query_tree(root)?.reply()?.children {
            let attrs = conn.get_window_attributes(win)?.reply()?;
            if attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            let prop = conn
                .get_property(false, win, net_wm_name, utf8, 0, 1024)?
                .reply()?;
            let title = String::from_utf8_lossy(&prop.value).trim().to_string();
            if !title.is_empty() {
                targets.push(CaptureTarget::Window { id: win, title });
            }
        }
        Ok(targets)
    }

    pub fn size_of(target: &CaptureTarget) -> Option<(u32, u32)> {
        let (conn, screen_num) = connect().ok()?;
        let drawable = drawable_of(&conn, screen_num, target).ok()?;
        let geom = conn.get_geometry(drawable).ok()?.reply().ok()?;
        Some((geom.width as u32, geom.height as u32))
    }

    fn drawable_of(
        conn: &RustConnection,
        screen_num: usize,
        target: &CaptureTarget,
    ) -> Result<u32> {
        Ok(match target {
            CaptureTarget::Screen { .. } => conn.setup().roots[screen_num].root,
            CaptureTarget::Window { id, .. } => *id,
        })
    }

    pub fn start(
        target: CaptureTarget,
        source: NativeVideoSource,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let (conn, screen_num) = connect()?;
        // Fail early if the target is already gone.
        let drawable = drawable_of(&conn, screen_num, &target)?;
        conn.get_geometry(drawable)?.reply()?;

        std::thread::Builder::new()
            .name("screen-share".into())
            .spawn(move || {
                let grab = || -> std::result::Result<Option<(Vec<u8>, u32, u32)>, String> {
                    let geom = match conn
                        .get_geometry(drawable)
                        .map_err(|e| e.to_string())?
                        .reply()
                    {
                        Ok(g) => g,
                        // The window is gone.
                        Err(_) => return Ok(None),
                    };
                    let image = conn
                        .get_image(
                            ImageFormat::Z_PIXMAP,
                            drawable,
                            0,
                            0,
                            geom.width,
                            geom.height,
                            u32::MAX,
                        )
                        .map_err(|e| e.to_string())?
                        .reply()
                        .map_err(|e| e.to_string())?;
                    if image.depth != 24 && image.depth != 32 {
                        return Err(format!("unsupported screen depth {}", image.depth));
                    }
                    Ok(Some((image.data, geom.width as u32, geom.height as u32)))
                };
                capture_loop(source, stop, grab);
            })?;
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    /// Windows captures the whole desktop; a single window is not offered yet.
    pub fn list_targets() -> std::result::Result<Vec<CaptureTarget>, String> {
        Ok(vec![CaptureTarget::Screen {
            name: "Entire screen".into(),
        }])
    }

    pub fn size_of(_target: &CaptureTarget) -> Option<(u32, u32)> {
        // SAFETY: GetSystemMetrics has no preconditions.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        (w > 0 && h > 0).then_some((w as u32, h as u32))
    }

    /// Copies the desktop into a 32-bit top-down BGRX buffer with GDI.
    fn grab_desktop() -> std::result::Result<Option<(Vec<u8>, u32, u32)>, String> {
        let (w, h) = size_of(&CaptureTarget::Screen {
            name: String::new(),
        })
        .ok_or("no screen size")?;
        // SAFETY: every handle is created here and released before returning;
        // the pixel buffer is sized for a 32-bit image of w x h pixels.
        unsafe {
            let screen = GetDC(std::ptr::null_mut());
            if screen.is_null() {
                return Err("GetDC failed".into());
            }
            let mem = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, w as i32, h as i32);
            let old = SelectObject(mem, bitmap as *mut c_void);
            let copied = BitBlt(mem, 0, 0, w as i32, h as i32, screen, 0, 0, SRCCOPY);

            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // Negative height: rows top-down, as the converter expects.
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut data = vec![0u8; (w as usize) * (h as usize) * 4];
            let lines = GetDIBits(
                mem,
                bitmap,
                0,
                h,
                data.as_mut_ptr() as *mut c_void,
                &mut info,
                DIB_RGB_COLORS,
            );

            SelectObject(mem, old);
            DeleteObject(bitmap as *mut c_void);
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);

            if copied == 0 {
                return Err("BitBlt failed".into());
            }
            if lines == 0 {
                return Err("GetDIBits failed".into());
            }
        }
        Ok(Some((data, w, h)))
    }

    pub fn start(
        target: CaptureTarget,
        source: NativeVideoSource,
        stop: Arc<AtomicBool>,
    ) -> std::result::Result<(), String> {
        if !matches!(target, CaptureTarget::Screen { .. }) {
            return Err("only the whole screen can be shared on Windows yet".into());
        }
        std::thread::Builder::new()
            .name("screen-share".into())
            .spawn(move || capture_loop(source, stop, grab_desktop))
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::*;

    pub fn list_targets() -> std::result::Result<Vec<CaptureTarget>, String> {
        Err("screen sharing is not implemented on this platform yet".into())
    }

    pub fn size_of(_target: &CaptureTarget) -> Option<(u32, u32)> {
        None
    }

    pub fn start(
        _target: CaptureTarget,
        _source: NativeVideoSource,
        _stop: Arc<AtomicBool>,
    ) -> std::result::Result<(), String> {
        Err("screen sharing is not implemented on this platform yet".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A solid BGRX image of one colour, as X11 returns it.
    fn solid(width: u32, height: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        (0..width * height).flat_map(|_| [b, g, r, 0]).collect()
    }

    #[test]
    fn captured_colours_survive_the_round_trip() {
        // Pure colours through BGRX -> I420 -> RGBA must come back close to
        // what was captured, so the shared screen shows the right colours.
        for (name, (b, g, r)) in [
            ("red", (0u8, 0u8, 255u8)),
            ("green", (0, 255, 0)),
            ("blue", (255, 0, 0)),
            ("white", (255, 255, 255)),
            ("grey", (128, 128, 128)),
        ] {
            let (w, h) = (16u32, 8u32);
            let image = solid(w, h, b, g, r);
            let i420 = bgrx_to_i420(&image, w, h, w as usize * 4);
            let rgba = i420_to_rgba(&i420);
            assert_eq!((rgba.width, rgba.height), (w, h));
            let got = [
                rgba.rgba[0] as i32,
                rgba.rgba[1] as i32,
                rgba.rgba[2] as i32,
            ];
            let want = [r as i32, g as i32, b as i32];
            for (gv, wv) in got.iter().zip(want.iter()) {
                assert!((gv - wv).abs() <= 4, "{name}: got {got:?}, want {want:?}");
            }
        }
    }

    #[test]
    fn list_targets_is_empty_or_starts_with_the_whole_screen() {
        // Without a display the listing reports an error; with one (Xvfb in
        // CI) the whole screen is always offered first.
        if let Ok(targets) = list_targets() {
            assert!(matches!(
                targets.first(),
                Some(CaptureTarget::Screen { .. })
            ));
        }
    }
}
