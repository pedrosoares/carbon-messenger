//! Where the client keeps its settings and session, so a restart stays signed
//! in. Stored as JSON in the per-user config directory.

use std::collections::HashMap;
use std::path::PathBuf;

use carbonis_protocol::User;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Session {
    /// Base URL of the server, e.g. `http://localhost:8080`.
    pub server_url: String,
    /// Bearer token from the last sign-in.
    pub token: Option<String>,
    /// The signed-in user, kept so the UI can show it before the first fetch.
    pub user: Option<User>,
}

impl Session {
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("carbonis").join("session.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default_with_url();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(Self::default_with_url)
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn clear_token(&mut self) {
        self.token = None;
        self.user = None;
    }

    fn default_with_url() -> Self {
        Self {
            server_url: "http://localhost:8080".to_string(),
            token: None,
            user: None,
        }
    }
}

/// Per-participant receive volumes, so a listener's choices survive rejoining
/// and restarting the app. Keyed by participant identity.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VoiceVolumes {
    pub volumes: HashMap<String, f32>,
}

impl VoiceVolumes {
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("carbonis").join("voice_volumes.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}
