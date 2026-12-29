//! Carbonis — a self-hosted, Discord-inspired chat for a community that
//! develops games. Native desktop client (Windows and Linux), built on egui
//! and the `carbonis-ui` widget crate.

mod app;
mod config;
mod net;
mod ptt;
mod slash;
mod voice;
mod voice_cloudflare;

fn main() -> eframe::Result {
    // Log to stderr so a packaged build stays quiet unless something is wrong.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();

    // The networking (REST + WebSocket) runs on a Tokio runtime. eframe does
    // not provide one, so we create it here and hand its handle to the app,
    // which spawns the background task onto it. The runtime stays alive for
    // the whole app.
    let runtime = tokio::runtime::Runtime::new().expect("create tokio runtime");
    let handle = runtime.handle().clone();

    // Window/menu icon: the same asset the Linux package installs into the
    // desktop menu, embedded so the binary carries it on every platform.
    let icon = {
        let img = image::load_from_memory(include_bytes!("../icons/carbonis-128.png"))
            .expect("decode window icon")
            .to_rgba8();
        egui::IconData {
            rgba: img.as_raw().clone(),
            width: img.width(),
            height: img.height(),
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([820.0, 540.0])
            .with_title("Carbonis")
            .with_icon(icon),
        ..Default::default()
    };

    eframe::run_native(
        "Carbonis",
        options,
        Box::new(move |cc| {
            let app = app::App::new(cc, handle.clone());
            Ok(Box::new(app) as Box<dyn eframe::App>)
        }),
    )
}
