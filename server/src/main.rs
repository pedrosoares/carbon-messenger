//! Carbonis server: HTTP API + WebSocket, SQLite storage.
//!
//! Configuration comes from environment variables:
//!   CARBONIS_LISTEN     listen address, default 0.0.0.0:8080
//!   CARBONIS_DB         SQLite database path, default carbonis.db
//!   CARBONIS_VOICE_URL  voice media server URL, default ws://localhost:7880
//!                       (what `livekit-server --dev` listens on)
//!   LIVEKIT_API_KEY     voice media server API key, default devkey
//!   LIVEKIT_API_SECRET  voice media server API secret, default secret

use std::sync::Arc;

use carbonis_server::{
    events, routes,
    state::{open_db, AppState, Hub},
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

    let db = open_db(&db_path).await.expect("open database");
    let state = AppState::new(db, Arc::new(Hub::default()));

    // Announce events to their members as they start.
    tokio::spawn(events::run(state.clone()));

    let app = routes::router(state.clone());

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| panic!("bind {listen}: {e}"));
    tracing::info!("Carbonis server listening on {listen}, database {db_path}");
    tracing::info!("voice media server: {}", state.voice.url());

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .expect("server error");
}
