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
    /// Whether microphone noise suppression is applied before audio is sent.
    /// Kept client-side so it works with any media backend. Defaults to on.
    #[serde(default = "default_noise_suppression")]
    pub noise_suppression: bool,
    /// Push-to-talk mode: the microphone is only sent while the bound key is
    /// held. `#[serde(default)]` keeps older session files loadable.
    #[serde(default)]
    pub voice_ptt_enabled: bool,
    /// The push-to-talk key as a hotkey string, e.g. `control+KeyB`. Empty
    /// means no key is bound yet.
    #[serde(default)]
    pub voice_ptt_key: String,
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
            noise_suppression: default_noise_suppression(),
            voice_ptt_enabled: false,
            voice_ptt_key: String::new(),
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

fn default_noise_suppression() -> bool {
    true
}

/// Check and tidy a server address typed on the sign-in screen.
///
/// The address must be `http://` or `https://` followed by a host. The
/// scheme is lower-cased, surrounding whitespace and trailing slashes are
/// dropped, so `http://host:8080/` and `http://host:8080` are the same
/// address. Returns the address to use, or a message naming the problem.
pub fn parse_server_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a server address.".into());
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(
            "The server address must start with http:// or https://, e.g. http://localhost:8080."
                .into(),
        );
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "The server address must start with http:// or https://, not {scheme}://."
        ));
    }
    let rest = rest.trim_end_matches('/');
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return Err("The server address needs a host, e.g. http://localhost:8080.".into());
    }
    Ok(format!("{scheme}://{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_volumes_round_trip_through_json() {
        // The chosen volumes must survive a restart: whatever `save` writes
        // is exactly what `load` reads back.
        let mut volumes = HashMap::new();
        volumes.insert("alice".to_string(), 0.5f32);
        volumes.insert("bob".to_string(), 0.0f32);
        volumes.insert("carol".to_string(), 2.0f32);
        let json = serde_json::to_string(&VoiceVolumes {
            volumes: volumes.clone(),
        })
        .unwrap();
        let back: VoiceVolumes = serde_json::from_str(&json).unwrap();
        assert_eq!(back.volumes, volumes);
    }

    #[test]
    fn voice_volumes_default_is_empty() {
        // A fresh install (or an unreadable file) starts with no stored
        // volumes, so every participant plays at the default.
        let loaded = VoiceVolumes::default();
        assert!(loaded.volumes.is_empty());
    }

    /// A session file written by an older client has no noise suppression
    /// field; loading it must not fail and must keep the default (on).
    #[test]
    fn older_session_file_defaults_noise_suppression_on() {
        let json = r#"{"server_url":"http://localhost:8080","token":null,"user":null}"#;
        let session: Session = serde_json::from_str(json).unwrap();
        assert!(session.noise_suppression);
    }

    #[test]
    fn server_url_accepts_http_and_https_with_host() {
        assert_eq!(
            parse_server_url("http://localhost:8080").as_deref(),
            Ok("http://localhost:8080")
        );
        assert_eq!(
            parse_server_url("https://chat.example.com").as_deref(),
            Ok("https://chat.example.com")
        );
        assert_eq!(
            parse_server_url("  HTTPS://chat.example.com  ").as_deref(),
            Ok("https://chat.example.com")
        );
    }

    #[test]
    fn server_url_refuses_missing_or_other_scheme() {
        for bad in ["localhost:8080", "ftp://host", "ws://host:8080", "://host"] {
            let err = parse_server_url(bad).unwrap_err();
            assert!(
                err.contains("http://") || err.contains("https://"),
                "message for {bad:?} should name the scheme requirement: {err}"
            );
        }
    }

    #[test]
    fn server_url_refuses_empty_or_hostless() {
        assert!(parse_server_url("").is_err());
        assert!(parse_server_url("   ").is_err());
        assert!(parse_server_url("http://").is_err());
        assert!(parse_server_url("http:///path").is_err());
        assert!(parse_server_url("http://ho st").is_err());
    }

    #[test]
    fn server_url_trailing_slash_is_removed() {
        assert_eq!(
            parse_server_url("http://host:8080/").as_deref(),
            Ok("http://host:8080")
        );
        assert_eq!(
            parse_server_url("http://host:8080///").as_deref(),
            Ok("http://host:8080")
        );
        assert_eq!(
            parse_server_url("http://host:8080").as_deref(),
            parse_server_url("http://host:8080/").as_deref()
        );
    }

    /// A session file from before the voice and server-address fields loads
    /// with the stored address and the defaults for the newer fields.
    #[test]
    fn older_session_file_loads_default_address() {
        let json = r#"{"server_url":"http://localhost:8080","token":"abc","user":null}"#;
        let session: Session = serde_json::from_str(json).unwrap();
        assert_eq!(session.server_url, "http://localhost:8080");
        assert_eq!(session.token.as_deref(), Some("abc"));
        assert!(session.noise_suppression);
        assert!(!session.voice_ptt_enabled);
        assert!(session.voice_ptt_key.is_empty());
    }

    /// The setting survives a restart: what is saved is what loads back.
    #[test]
    fn noise_suppression_round_trips() {
        for enabled in [true, false] {
            let session = Session {
                server_url: "http://localhost:8080".to_string(),
                token: Some("t".to_string()),
                user: None,
                noise_suppression: enabled,
                voice_ptt_enabled: false,
                voice_ptt_key: String::new(),
            };
            let json = serde_json::to_string(&session).unwrap();
            let loaded: Session = serde_json::from_str(&json).unwrap();
            assert_eq!(loaded.noise_suppression, enabled);
        }
    }
}
