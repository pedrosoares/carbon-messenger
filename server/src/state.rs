//! Shared application state: the database pool and the live-event hub.

use std::{collections::HashMap, sync::Arc};

use carbonis_protocol::ServerEvent;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Pool, Sqlite};
use tokio::sync::{mpsc, Mutex};
use uuid::Uuid;

pub type Db = Pool<Sqlite>;

/// Pushes events to the WebSocket connections of online users.
///
/// Each connected socket registers an unbounded channel. The hub delivers to
/// whoever it is given: callers authorize the recipients before anything is
/// queued (channel events through `permissions::send_to_channel`).
#[derive(Default)]
pub struct Hub {
    /// user id -> one sender per open socket
    connections: Mutex<HashMap<Uuid, Vec<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl Hub {
    pub async fn register(&self, user_id: Uuid) -> mpsc::UnboundedReceiver<ServerEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.connections
            .lock()
            .await
            .entry(user_id)
            .or_default()
            .push(tx);
        rx
    }

    pub async fn unregister(&self, user_id: Uuid, rx: &mpsc::UnboundedReceiver<ServerEvent>) {
        let mut conns = self.connections.lock().await;
        if let Some(senders) = conns.get_mut(&user_id) {
            // Drop the senders that belong to this receiver. An unbounded
            // sender is only "live" while its receiver exists, so we can
            // simply drop senders whose channel is closed.
            senders.retain(|tx| !tx.is_closed());
            if senders.is_empty() {
                conns.remove(&user_id);
            }
        }
        // Mark this receiver's senders closed by dropping nothing here; the
        // receiver is dropped by the caller right after, which closes them.
        let _ = rx;
    }

    /// Whether `user_id` has at least one open socket.
    pub async fn is_connected(&self, user_id: Uuid) -> bool {
        self.connections
            .lock()
            .await
            .get(&user_id)
            .is_some_and(|senders| senders.iter().any(|tx| !tx.is_closed()))
    }

    /// Send `event` to every open socket of `user_id`.
    pub async fn send_to_user(&self, user_id: Uuid, event: ServerEvent) {
        let conns = self.connections.lock().await;
        if let Some(senders) = conns.get(&user_id) {
            for tx in senders {
                let _ = tx.send(event.clone());
            }
        }
    }

    /// Send `event` to every online member of `server_id`.
    pub async fn send_to_server(&self, _server_id: Uuid, member_ids: &[Uuid], event: ServerEvent) {
        for user_id in member_ids {
            self.send_to_user(*user_id, event.clone()).await;
        }
    }

    /// Close every open socket of `user_id`. Used when a bot's token is
    /// reset: the old token must stop working immediately, live connections
    /// included. Dropping the senders closes the channels, which ends the
    /// socket tasks.
    pub async fn close_user(&self, user_id: Uuid) {
        let mut conns = self.connections.lock().await;
        conns.remove(&user_id);
    }
}

pub type SharedHub = Arc<Hub>;

/// Open (creating if needed) the SQLite database at `path` and run migrations.
pub async fn open_db(path: &str) -> Result<Db, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        // WAL lets readers and the writer run concurrently, which matters
        // with ~100 clients.
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(options)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub hub: SharedHub,
    /// In-memory tracking of who is taking part in which Activity (ticket
    /// #17). Shared by every clone so the relay sees one consistent view.
    pub activities: Arc<crate::activities::ActivityRegistry>,
    /// The voice media backend, chosen by configuration (NFR-4). Used when the
    /// LiveKit backend is configured.
    pub voice: Arc<dyn crate::voice::MediaProvider>,
    /// The Cloudflare Realtime backend (ticket #10), set only when
    /// `CARBONIS_VOICE_BACKEND=cloudflare`. When set, voice joins use it
    /// instead of `voice`.
    pub cloudflare: Option<Arc<crate::voice_cloudflare::CloudflareVoice>>,
    /// Directory where uploaded files are stored on disk (self-hosted, no
    /// third-party storage). Created on demand by the uploads module.
    pub storage_dir: std::path::PathBuf,
    /// Maximum size, in bytes, of a single uploaded file. Uploads larger than
    /// this are rejected. Configurable via `CARBONIS_MAX_UPLOAD_BYTES`.
    pub max_upload_bytes: u64,
    /// Maximum size, in bytes, of a profile picture or server icon (ticket
    /// #69). Configurable via `CARBONIS_MAX_AVATAR_BYTES`.
    pub max_avatar_bytes: u64,
    /// Slash commands waiting for their bot to answer.
    pub interactions: Arc<crate::commands::Interactions>,
    /// How long a bot has to answer a slash command.
    pub command_timeout: std::time::Duration,
}

/// Default per-file upload limit: 10 MiB.
pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;

/// Default profile picture / server icon limit: 2 MiB (ticket #69).
pub const DEFAULT_MAX_AVATAR_BYTES: u64 = 2 * 1024 * 1024;

/// Default time a bot has to answer a slash command.
pub const DEFAULT_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The LiveKit provider and the optional Cloudflare backend, as built by
/// [`voice_from_env`].
pub type VoiceBackends = (
    Arc<dyn crate::voice::MediaProvider>,
    Option<Arc<crate::voice_cloudflare::CloudflareVoice>>,
);

/// Build the voice backend selected by `CARBONIS_VOICE_BACKEND` (ticket #10).
/// Returns the LiveKit provider always (it is cheap and holds only config),
/// and the Cloudflare backend when that one is selected. A misconfigured
/// Cloudflare backend is an error here, so the server can stop at startup.
pub fn voice_from_env() -> std::result::Result<VoiceBackends, String> {
    let kind = crate::voice::VoiceBackendKind::from_env()?;
    let livekit: Arc<dyn crate::voice::MediaProvider> =
        Arc::new(crate::voice::LiveKitProvider::from_env());
    match kind {
        crate::voice::VoiceBackendKind::LiveKit => Ok((livekit, None)),
        crate::voice::VoiceBackendKind::Cloudflare => {
            let config = crate::voice_cloudflare::CloudflareConfig::from_env()?;
            let api = crate::voice_cloudflare::CloudflareRealtime::new(config);
            Ok((
                livekit,
                Some(Arc::new(crate::voice_cloudflare::CloudflareVoice::new(api))),
            ))
        }
    }
}

impl AppState {
    /// Build state with the voice backend from the environment. Panics on a
    /// misconfigured backend; `main` checks [`voice_from_env`] first and exits
    /// with the message instead.
    pub fn new(db: Db, hub: SharedHub) -> Self {
        let (voice, cloudflare) = voice_from_env().unwrap_or_else(|e| panic!("{e}"));
        Self {
            db,
            hub,
            activities: Arc::new(crate::activities::ActivityRegistry::default()),
            voice,
            cloudflare,
            storage_dir: std::path::PathBuf::from("uploads"),
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            max_avatar_bytes: DEFAULT_MAX_AVATAR_BYTES,
            interactions: Arc::default(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    /// Build state with an explicit upload storage directory and size limit.
    /// Used by `main` (from environment variables) and by tests that exercise
    /// uploads in a temporary directory.
    pub fn with_upload_config(
        db: Db,
        hub: SharedHub,
        storage_dir: impl Into<std::path::PathBuf>,
        max_upload_bytes: u64,
    ) -> Self {
        let (voice, cloudflare) = voice_from_env().unwrap_or_else(|e| panic!("{e}"));
        Self {
            db,
            hub,
            activities: Arc::new(crate::activities::ActivityRegistry::default()),
            voice,
            cloudflare,
            storage_dir: storage_dir.into(),
            max_upload_bytes,
            max_avatar_bytes: DEFAULT_MAX_AVATAR_BYTES,
            interactions: Arc::default(),
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }
}
