//! A companion window that hosts one Activity's webview (ticket #17).
//!
//! A native webview (WebKitGTK on Linux, WebView2 on Windows) renders into
//! its own OS surface, so it cannot be drawn inside egui's single rendered
//! window — especially not on Wayland, where a foreign surface cannot be
//! reparented into another application's window. The Activity therefore runs
//! in a companion window tied to the channel, created on its own thread with
//! its own event loop (`tao` + `wry`).
//!
//! The webview is sandboxed:
//! - it is never given the user's session token; the only bridge is
//!   `window.carbonis` (the current user's display name, the participant
//!   list, and a message relay);
//! - navigation is restricted to `http:`/`https:` URLs, so `file:` and other
//!   schemes that could reach the local disk are refused;
//! - it has no API to the server beyond the relay, and the server only
//!   forwards relayed messages to participants of the same Activity.

use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use carbonis_protocol::ActivityParticipant;
#[cfg(target_os = "linux")]
use tao::platform::unix::EventLoopBuilderExtUnix;
#[cfg(target_os = "windows")]
use tao::platform::windows::{EventLoopBuilderExtWindows, WindowBuilderExtWindows};
use tao::{
    event::{Event, WindowEvent as TaoWindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};
use tokio::sync::mpsc;
use uuid::Uuid;

/// How often the window thread wakes up to drain commands from the UI thread.
const POLL_INTERVAL: Duration = Duration::from_millis(30);

/// Commands the UI thread sends to the window thread.
pub enum WindowCommand {
    /// Replace the participant list shown to the web app.
    SetParticipants(Vec<ActivityParticipant>),
    /// Deliver a message relayed from another participant.
    RelayMessage {
        from: String,
        payload: serde_json::Value,
    },
    /// Close the window.
    Close,
}

/// Events the window thread sends to the UI thread.
pub enum ActivityWindowEvent {
    /// The web app called `window.carbonis.send(payload)`; the payload is the
    /// JSON text it sent.
    Message(String),
    /// The window was closed, by the user or by [`WindowCommand::Close`].
    Closed,
}

/// A running Activity window, tied to the channel it was started in.
///
/// Dropping the handle asks the window to close; the UI should also send
/// [`Command::LeaveActivity`](crate::net::Command::LeaveActivity) so the
/// server drops the participant.
pub struct ActivityWindow {
    /// The channel the Activity runs in.
    pub channel_id: Uuid,
    /// The Activity being run.
    pub activity_id: Uuid,
    cmd_tx: std_mpsc::Sender<WindowCommand>,
}

impl Drop for ActivityWindow {
    fn drop(&mut self) {
        // Ask the window thread to exit. If it already did, this fails
        // silently.
        let _ = self.cmd_tx.send(WindowCommand::Close);
    }
}

impl ActivityWindow {
    /// Open a window for one Activity and return its handle plus the channel
    /// of events coming from the webview.
    ///
    /// `url` must be absolute (the caller resolves relative Activity URLs
    /// against the server's base URL).
    pub fn open(
        channel_id: Uuid,
        activity_id: Uuid,
        title: String,
        url: String,
        username: String,
        participants: Vec<ActivityParticipant>,
    ) -> (ActivityWindow, mpsc::UnboundedReceiver<ActivityWindowEvent>) {
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WindowCommand>();
        let (out_tx, out_rx) = mpsc::unbounded_channel::<ActivityWindowEvent>();

        std::thread::Builder::new()
            .name("activity-window".into())
            .spawn(move || run_window(title, url, username, participants, cmd_rx, out_tx))
            // A thread that cannot be spawned is a system failure; the UI
            // keeps working and simply has no window.
            .ok();

        (
            ActivityWindow {
                channel_id,
                activity_id,
                cmd_tx,
            },
            out_rx,
        )
    }

    /// Send a command to the window thread.
    pub fn send(&self, cmd: WindowCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

/// The window thread: owns the event loop, the window and the webview.
fn run_window(
    title: String,
    url: String,
    username: String,
    participants: Vec<ActivityParticipant>,
    cmd_rx: std_mpsc::Receiver<WindowCommand>,
    out_tx: mpsc::UnboundedSender<ActivityWindowEvent>,
) {
    // If anything fails (no display, no webview), tell the UI the window is
    // gone and exit the thread.
    let fail = |out_tx: &mpsc::UnboundedSender<ActivityWindowEvent>| {
        let _ = out_tx.send(ActivityWindowEvent::Closed);
    };

    // On Linux `wry` embeds the webview into a GTK window that shares the
    // X11 display, so GTK must be initialised before the window and webview
    // are built, and its main loop pumped alongside the window event loop.
    #[cfg(target_os = "linux")]
    if gtk::init().is_err() {
        fail(&out_tx);
        return;
    }

    // The window lives on its own thread, so the event loop must be allowed
    // to be created off the main thread; tao panics otherwise on both Linux
    // and Windows.
    let mut builder = EventLoopBuilder::<()>::new();
    builder.with_any_thread(true);
    let mut event_loop = builder.build();
    let window_builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(tao::dpi::LogicalSize::new(960.0, 720.0));
    // tao and winit (the main window) both default to the Win32 class name
    // "Window Class". The first registration wins, so this window would get
    // winit's window procedure, which misreads tao's creation data and
    // crashes. A name of its own keeps the two apart.
    #[cfg(target_os = "windows")]
    let window_builder = window_builder.with_window_classname("Carbonis Activity");
    let window = match window_builder.build(&event_loop) {
        Ok(w) => w,
        Err(_) => {
            fail(&out_tx);
            return;
        }
    };

    // tao windows start hidden. Map the window *before* the webview is
    // embedded: on Linux `wry` wraps this X11 window in a GTK window, and a
    // GTK window built on top of an unmapped X11 surface never paints.
    window.set_visible(true);

    // The page-load channel lets the loop re-push the participant list once
    // the page is live, so an update that arrived while the page was still
    // loading is not lost.
    let (load_tx, load_rx) = std_mpsc::channel::<()>();
    let load_tx_for_handler = load_tx.clone();

    let out_for_ipc = out_tx.clone();
    let webview = match wry::WebViewBuilder::new()
        .with_url(&url)
        .with_initialization_script(init_script(&username, &participants))
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            let _ = out_for_ipc.send(ActivityWindowEvent::Message(req.body().clone()));
        })
        // Sandbox: only http(s) navigations are allowed, so the web app
        // cannot navigate to `file:` or other schemes that could reach the
        // local disk.
        .with_navigation_handler(|url: String| {
            let lower = url.to_ascii_lowercase();
            lower.starts_with("http://") || lower.starts_with("https://")
        })
        .with_on_page_load_handler(move |evt, _url| {
            if matches!(evt, wry::PageLoadEvent::Finished) {
                let _ = load_tx_for_handler.send(());
            }
        })
        .build(&window)
    {
        Ok(wv) => wv,
        Err(_) => {
            fail(&out_tx);
            return;
        }
    };

    // Keep the latest participant list so a page (re)load can be re-seeded
    // with it.
    let mut participants = participants;

    // `run_return`, not `run`: `run` ends the whole process when the loop
    // exits, so closing the Activity would quit the app.
    event_loop.run_return(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + POLL_INTERVAL);

        // On Linux the webview lives in a GTK window, so GTK's main loop has
        // to be pumped for the webview to render and process events.
        #[cfg(target_os = "linux")]
        gtk::main_iteration_do(false);

        // Drain commands from the UI thread.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                WindowCommand::SetParticipants(list) => {
                    participants = list;
                    let _ = webview.evaluate_script(&participants_js(&participants));
                }
                WindowCommand::RelayMessage { from, payload } => {
                    let _ = webview.evaluate_script(&relay_js(&from, &payload));
                }
                WindowCommand::Close => {
                    let _ = out_tx.send(ActivityWindowEvent::Closed);
                    *control_flow = ControlFlow::Exit;
                }
            }
        }

        // Re-push the participant list once the page has (re)loaded.
        while load_rx.try_recv().is_ok() {
            let _ = webview.evaluate_script(&participants_js(&participants));
        }

        if let Event::WindowEvent {
            event: TaoWindowEvent::CloseRequested,
            ..
        } = event
        {
            let _ = out_tx.send(ActivityWindowEvent::Closed);
            *control_flow = ControlFlow::Exit;
        }
    });
}

/// The script that defines `window.carbonis` before the page's own scripts
/// run: the current user's display name, the participant list, and the
/// message relay. The webview is never given the session token.
///
/// The bridge the page sees:
///   `window.carbonis.self`          `{ username }` — the current user
///   `window.carbonis.participants`  `[{ user_id, username }, ...]`
///   `window.carbonis.send(payload)` relay an opaque payload to the others
///   `window.carbonis.onMessage(cb)` register a callback for incoming messages
///
/// Incoming messages are delivered by the client through
/// `window.__carbonis_message(message)`, which dispatches to the callback
/// registered with `onMessage`. A message is either
///   `{ type: "participants", participants: [...] }` or
///   `{ type: "message", from: <username>, payload: <opaque> }`.
fn init_script(username: &str, participants: &[ActivityParticipant]) -> String {
    format!(
        "window.carbonis = {{\n  \
         self: {{ username: {} }},\n  \
         participants: {},\n  \
         send: function(payload) {{\n    \
         try {{ window.ipc.postMessage(JSON.stringify(payload)); }} catch (e) {{}}\n  }},\n  \
         onMessage: function(callback) {{ window.__carbonis_on_message = callback; }}\n}};\n\
         window.__carbonis_message = function(message) {{\n    \
         try {{ if (window.__carbonis_on_message) window.__carbonis_on_message(message); }} \
         catch (e) {{}}\n}};\n",
        json_string(username),
        participants_json(participants),
    )
}

/// The script that pushes a participant list update into the page.
fn participants_js(participants: &[ActivityParticipant]) -> String {
    format!(
        "window.__carbonis_message({{ type: \"participants\", participants: {} }});",
        participants_json(participants),
    )
}

/// The script that delivers a relayed message into the page.
fn relay_js(from: &str, payload: &serde_json::Value) -> String {
    format!(
        "window.__carbonis_message({{ type: \"message\", from: {}, payload: {} }});",
        json_string(from),
        payload,
    )
}

fn participants_json(participants: &[ActivityParticipant]) -> String {
    serde_json::to_string(participants).unwrap_or_else(|_| "[]".into())
}

/// A JSON string literal, so a display name can never break out of the
/// script it is embedded in.
fn json_string(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn participant(name: &str) -> ActivityParticipant {
        ActivityParticipant {
            user_id: Uuid::new_v4(),
            username: name.to_string(),
        }
    }

    /// The init script must define the whole bridge the example activity uses,
    /// and the dispatcher the client calls to deliver incoming messages.
    #[test]
    fn init_script_defines_the_bridge() {
        let js = init_script("alice", &[participant("bob")]);
        assert!(js.contains("window.carbonis = {"));
        assert!(js.contains("self: { username: \"alice\" }"));
        assert!(js.contains("participants: [{\"user_id\""));
        assert!(js.contains("\"username\":\"bob\""));
        assert!(js.contains("send: function(payload)"));
        assert!(js.contains("window.ipc.postMessage"));
        assert!(js.contains("onMessage: function(callback)"));
        assert!(js.contains("window.__carbonis_on_message = callback"));
        assert!(js.contains("window.__carbonis_message = function(message)"));
        // Braces must balance or the page's script would be a syntax error.
        let open = js.matches('{').count();
        let close = js.matches('}').count();
        assert_eq!(open, close, "unbalanced braces in init script: {js}");
    }

    /// A display name must never be able to break out of the script literal.
    #[test]
    fn init_script_escapes_display_name() {
        let js = init_script("a\"}; alert(1); //", &[]);
        // The quote in the name is escaped to \", so the string literal cannot
        // be terminated early and the rest run as script.
        assert!(js.contains("a\\\""), "quote not escaped: {js}");
        // The unescaped breakout sequence (a, quote, brace) must not appear.
        assert!(!js.contains("a\"}"), "unescaped breakout: {js}");
    }

    #[test]
    fn participant_update_script_shape() {
        let js = participants_js(&[participant("bob")]);
        assert!(
            js.starts_with("window.__carbonis_message({ type: \"participants\", participants: [")
        );
        assert!(js.contains("\"username\":\"bob\""));
        assert!(js.ends_with("});"));
    }

    #[test]
    fn relay_script_shape() {
        let payload = serde_json::json!({ "type": "stroke", "color": "#fff" });
        let js = relay_js("bob", &payload);
        assert!(js.starts_with(
            "window.__carbonis_message({ type: \"message\", from: \"bob\", payload: "
        ));
        assert!(js.contains("\"type\":\"stroke\""));
        assert!(js.ends_with("});"));
    }
}
