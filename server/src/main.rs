//! Carbonis server: HTTP API + WebSocket, SQLite storage.
//!
//! Configuration comes from environment variables:
//!   CARBONIS_LISTEN           listen address, default 0.0.0.0:8080
//!   CARBONIS_DB               SQLite database path, default carbonis.db
//!   CARBONIS_STORAGE_DIR      directory for uploaded files, default "uploads"
//!   CARBONIS_MAX_UPLOAD_BYTES maximum size of one uploaded file in bytes,
//!                             default 10485760 (10 MiB)
//!   CARBONIS_MAX_AVATAR_BYTES maximum size of a profile picture or server
//!                             icon in bytes, default 2097152 (2 MiB)
//!   CARBONIS_VOICE_URL        voice media server URL, default ws://localhost:7880
//!                             (what `livekit-server --dev` listens on)
//!   LIVEKIT_API_KEY           voice media server API key, default devkey
//!   LIVEKIT_API_SECRET        voice media server API secret, default secret
//!   CARBONIS_VOICE_BACKEND    `livekit` (default) or `cloudflare` (ticket #10)
//!   CLOUDFLARE_REALTIME_APP_ID, CLOUDFLARE_REALTIME_APP_SECRET,
//!   CLOUDFLARE_TURN_KEY_ID, CLOUDFLARE_TURN_KEY_API_TOKEN
//!                             required with the cloudflare backend
//!   CLOUDFLARE_REALTIME_API_URL  optional Cloudflare API base URL

use std::sync::Arc;

use carbonis_server::{
    events, routes,
    state::{
        open_db, voice_from_env, AppState, Hub, DEFAULT_MAX_AVATAR_BYTES, DEFAULT_MAX_UPLOAD_BYTES,
    },
};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "carbonis_server=info".into()),
        )
        .init();

    let listen = std::env::var("CARBONIS_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let db_path = std::env::var("CARBONIS_DB").unwrap_or_else(|_| "carbonis.db".into());
    let storage_dir = std::env::var("CARBONIS_STORAGE_DIR").unwrap_or_else(|_| "uploads".into());
    let max_upload_bytes = std::env::var("CARBONIS_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_UPLOAD_BYTES);

    // Check the voice backend before anything else, so a missing or wrong
    // setting stops the server with a message instead of a panic (ticket #10).
    let _ = voice_from_env().unwrap_or_else(|e| {
        eprintln!("carbonis-server: {e}");
        std::process::exit(1);
    });

    let max_avatar_bytes = std::env::var("CARBONIS_MAX_AVATAR_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MAX_AVATAR_BYTES);

    let db = open_db(&db_path).await.expect("open database");
    let mut state =
        AppState::with_upload_config(db, Arc::new(Hub::default()), storage_dir, max_upload_bytes);
    state.max_avatar_bytes = max_avatar_bytes;

    // Announce events to their members as they start.
    tokio::spawn(events::run(state.clone()));

    let app = routes::router(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| panic!("bind {listen}: {e}"));
    tracing::info!("Carbonis server listening on {listen}, database {db_path}");
    match &state.cloudflare {
        Some(_) => tracing::info!("voice backend: cloudflare realtime"),
        None => tracing::info!("voice media server: {}", state.voice.url()),
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("server error");
}
