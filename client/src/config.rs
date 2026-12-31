//! Where the client keeps its settings and session, so a restart stays signed
//! in. Stored as JSON in the per-user config directory.

use std::collections::HashMap;
use std::path::PathBuf;

use carbonis_protocol::User;
use serde::{Deserialize, Serialize};

/// The address a client starts with when no server has been saved yet.
pub const DEFAULT_SERVER_URL: &str = "http://localhost:8080";

/// A server the client has signed in to, kept in the saved list. Each one has
/// its own token and user, so signing in to one does not sign out the others.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedServer {
    /// Base URL of the server, e.g. `http://localhost:8080`.
    pub url: String,
    /// Bearer token from the last sign-in to this server.
    pub token: Option<String>,
    /// The user signed in to this server, kept so the UI can show it before
    /// the first fetch.
    pub user: Option<User>,
}

/// The session file written before the saved list (ticket #67): one address,
/// its token and its user at the top level.
#[derive(Deserialize)]
struct LegacyAddress {
    #[serde(default)]
    server_url: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    user: Option<User>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Session {
    /// The saved servers, in the order they were first signed in to.
    #[serde(default)]
    pub servers: Vec<SavedServer>,
    /// The address of the server the client is signed in to, or last chose.
    /// Empty when none is chosen.
    #[serde(default)]
    pub active_server: String,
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
            return Self::default_session();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| Self::from_json(&s))
            .unwrap_or_else(Self::default_session)
    }

    /// Read a session file. A file in the single-address format from #67
    /// becomes a one-item saved list, so a signed-in user stays signed in.
    pub fn from_json(text: &str) -> Option<Self> {
        let mut session: Session = serde_json::from_str(text).ok()?;
        if session.servers.is_empty() {
            if let Ok(legacy) = serde_json::from_str::<LegacyAddress>(text) {
                if !legacy.server_url.is_empty() {
                    session.active_server = legacy.server_url.clone();
                    session.servers.push(SavedServer {
                        url: legacy.server_url,
                        token: legacy.token,
                        user: legacy.user,
                    });
                }
            }
        }
        Some(session)
    }

    /// The saved server the client is using, if any.
    pub fn active(&self) -> Option<&SavedServer> {
        self.servers.iter().find(|s| s.url == self.active_server)
    }

    /// Base URL of the active server, or the default address when none is.
    pub fn active_url(&self) -> String {
        self.active()
            .map_or_else(|| DEFAULT_SERVER_URL.to_string(), |s| s.url.clone())
    }

    /// Token of the active server, if it is signed in.
    pub fn active_token(&self) -> Option<&str> {
        self.active().and_then(|s| s.token.as_deref())
    }

    /// The user signed in to the active server.
    pub fn active_user(&self) -> Option<&User> {
        self.active().and_then(|s| s.user.as_ref())
    }

    /// Make a saved server the active one. Unknown addresses are ignored.
    pub fn select_server(&mut self, url: &str) {
        if self.servers.iter().any(|s| s.url == url) {
            self.active_server = url.to_string();
        }
    }

    /// Record a successful sign-in to `url`: the server is added to the list
    /// if new, its token and user are stored, and it becomes the active one.
    /// Other saved servers are left as they are.
    pub fn sign_in(&mut self, url: &str, token: String, user: User) {
        let index = match self.servers.iter().position(|s| s.url == url) {
            Some(index) => index,
            None => {
                self.servers.push(SavedServer {
                    url: url.to_string(),
                    token: None,
                    user: None,
                });
                self.servers.len() - 1
            }
        };
        self.active_server = url.to_string();
        let server = &mut self.servers[index];
        server.token = Some(token);
        server.user = Some(user);
    }

    /// Remove a saved server from the list. Its token goes with it; the other
    /// servers keep theirs.
    pub fn remove_server(&mut self, url: &str) {
        self.servers.retain(|s| s.url != url);
        if self.active_server == url {
            self.active_server.clear();
        }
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

    /// Sign the active server out: its token and user are dropped, but it
    /// stays in the saved list.
    pub fn clear_token(&mut self) {
        let active = self.active_server.clone();
        if let Some(server) = self.servers.iter_mut().find(|s| s.url == active) {
            server.token = None;
            server.user = None;
        }
    }

    fn default_session() -> Self {
        Self {
            servers: Vec::new(),
            active_server: String::new(),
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

    /// A session file from #67 (one address, token at the top level) becomes
    /// a one-item saved list that is still signed in, and the newer fields
    /// keep their defaults.
    #[test]
    fn single_address_session_file_becomes_one_item_list() {
        let json = r#"{"server_url":"http://localhost:8080","token":"abc","user":null}"#;
        let session = Session::from_json(json).unwrap();
        assert_eq!(session.servers.len(), 1);
        assert_eq!(session.servers[0].url, "http://localhost:8080");
        assert_eq!(session.active_url(), "http://localhost:8080");
        assert_eq!(session.active_token(), Some("abc"));
        assert!(session.noise_suppression);
        assert!(!session.voice_ptt_enabled);
        assert!(session.voice_ptt_key.is_empty());
    }

    /// A single-address file saved while signed out still becomes one item,
    /// with no token.
    #[test]
    fn single_address_session_file_without_token_keeps_address() {
        let json = r#"{"server_url":"https://chat.example.com","token":null,"user":null}"#;
        let session = Session::from_json(json).unwrap();
        assert_eq!(session.servers.len(), 1);
        assert_eq!(session.active_url(), "https://chat.example.com");
        assert_eq!(session.active_token(), None);
    }

    /// Once the list is in use, the old fields are not read again: removing
    /// every server does not bring a legacy address back.
    #[test]
    fn saved_list_file_is_not_migrated_again() {
        let json = r#"{"servers":[],"active_server":"","noise_suppression":true}"#;
        let session = Session::from_json(json).unwrap();
        assert!(session.servers.is_empty());
        assert_eq!(session.active_url(), DEFAULT_SERVER_URL);
    }

    /// Signing in to two servers keeps both, each with its own token, and
    /// both survive a save and load.
    #[test]
    fn two_signed_in_servers_round_trip_with_own_tokens() {
        let mut session = Session::default();
        session.sign_in("http://a:8080", "token-a".into(), test_user("a"));
        session.sign_in("http://b:8080", "token-b".into(), test_user("b"));
        assert_eq!(session.active_url(), "http://b:8080");

        let json = serde_json::to_string(&session).unwrap();
        let loaded = Session::from_json(&json).unwrap();
        assert_eq!(loaded.servers.len(), 2);
        assert_eq!(loaded.servers[0].url, "http://a:8080");
        assert_eq!(loaded.servers[0].token.as_deref(), Some("token-a"));
        assert_eq!(loaded.servers[1].token.as_deref(), Some("token-b"));
        assert_eq!(loaded.active_url(), "http://b:8080");
    }

    /// Signing in again to a saved server updates it rather than adding a
    /// second entry.
    #[test]
    fn signing_in_to_known_server_does_not_duplicate_it() {
        let mut session = Session::default();
        session.sign_in("http://a:8080", "old".into(), test_user("a"));
        session.sign_in("http://a:8080", "new".into(), test_user("a"));
        assert_eq!(session.servers.len(), 1);
        assert_eq!(session.active_token(), Some("new"));
    }

    /// Choosing a saved server switches to it and leaves its token alone.
    #[test]
    fn selecting_a_server_switches_without_touching_tokens() {
        let mut session = Session::default();
        session.sign_in("http://a:8080", "token-a".into(), test_user("a"));
        session.sign_in("http://b:8080", "token-b".into(), test_user("b"));
        session.select_server("http://a:8080");
        assert_eq!(session.active_token(), Some("token-a"));
        session.select_server("http://unknown:8080");
        assert_eq!(session.active_url(), "http://a:8080");
    }

    /// Signing out clears only the active server's token.
    #[test]
    fn clear_token_only_signs_out_the_active_server() {
        let mut session = Session::default();
        session.sign_in("http://a:8080", "token-a".into(), test_user("a"));
        session.sign_in("http://b:8080", "token-b".into(), test_user("b"));
        session.clear_token();
        assert_eq!(session.active_token(), None);
        assert_eq!(session.servers.len(), 2);
        session.select_server("http://a:8080");
        assert_eq!(session.active_token(), Some("token-a"));
    }

    /// Removing one server keeps the others, with their tokens, and the
    /// removed one does not come back after a save and load.
    #[test]
    fn removed_server_stays_removed_and_others_stay() {
        let mut session = Session::default();
        session.sign_in("http://a:8080", "token-a".into(), test_user("a"));
        session.sign_in("http://b:8080", "token-b".into(), test_user("b"));
        session.remove_server("http://b:8080");

        let json = serde_json::to_string(&session).unwrap();
        let loaded = Session::from_json(&json).unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].url, "http://a:8080");
        assert_eq!(loaded.servers[0].token.as_deref(), Some("token-a"));
        assert!(!json.contains("http://b:8080"));
    }

    fn test_user(name: &str) -> User {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::nil(),
            "email": format!("{name}@example.com"),
            "username": name,
            "created_at": 0,
        }))
        .expect("test user json matches the User type")
    }

    /// The setting survives a restart: what is saved is what loads back.
    #[test]
    fn noise_suppression_round_trips() {
        for enabled in [true, false] {
            let session = Session {
                servers: Vec::new(),
                active_server: String::new(),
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
