//! Voice channels: the media-provider interface and the self-hosted
//! LiveKit backend.
//!
//! The rest of the server only talks to [`MediaProvider`], so the backend is
//! chosen by configuration alone (NFR-4): this module ships the LiveKit
//! backend, and another backend (e.g. Cloudflare) only has to implement the
//! same trait. Clients never see the backend's credentials — they get a URL
//! and a signed access token from the voice-token route, which checks join
//! permission first (NFR-2).
//!
//! The Cloudflare Realtime backend lives in [`crate::voice_cloudflare`]; it is
//! selected by the same configuration mechanism.
//!
//! Configuration comes from environment variables:
//!   CARBONIS_VOICE_BACKEND  `livekit` (default) or `cloudflare`
//!   CARBONIS_VOICE_URL    media server URL, default ws://localhost:7880
//!                         (what `livekit-server --dev` listens on)
//!   LIVEKIT_API_KEY       media server API key, default devkey
//!   LIVEKIT_API_SECRET    media server API secret, default secret
//!
//! The defaults match `livekit-server --dev`, so a local dev server needs no
//! configuration and no third-party account.

use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// A boxed future returned by [`MediaProvider`] methods that call the media
/// server over the network.
pub type MediaFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the server knows about one participant joining a voice room.
#[derive(Clone, Debug)]
pub struct ParticipantGrant {
    /// The participant's identity on the media server; the Carbonis user id.
    pub identity: String,
    /// The display name other participants see.
    pub display_name: String,
    /// The room to join; the Carbonis voice channel id.
    pub room: String,
    /// Whether the participant may publish audio. The server sets this from
    /// the member's Speak permission, so a listen-only member cannot send
    /// audio even with a hand-crafted client.
    pub can_publish: bool,
    /// Whether the participant may publish webcam video. The server sets
    /// this from the member's Video permission, so a member without it
    /// cannot send video even with a hand-crafted client.
    pub can_publish_video: bool,
    /// Whether the participant may share a screen, window or game (publish
    /// the `screen_share` and `screen_share_audio` sources). The server sets
    /// this from the member's Stream permission, so a member without it
    /// cannot start a share even with a hand-crafted client.
    pub can_stream: bool,
}

/// One participant the media server reports in a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomParticipant {
    /// The room they are in; the Carbonis voice channel id.
    pub room: String,
    /// Their identity on the media server; the Carbonis user id.
    pub identity: String,
    pub muted: bool,
    pub camera: bool,
    pub streaming: bool,
}

/// A voice media backend.
///
/// One interface, chosen by configuration: the server code never names a
/// concrete backend, so switching backends is a configuration change only.
pub trait MediaProvider: Send + Sync {
    /// The URL clients connect to, e.g. `ws://localhost:7880`.
    fn url(&self) -> &str;

    /// Issue an access token for one participant joining `grant.room`.
    fn access_token(&self, grant: &ParticipantGrant) -> String;

    /// Change whether `identity`, who is already in `room`, may publish audio.
    /// The media server enforces it, so a member whose publish right is taken
    /// away stops being heard even if their client keeps sending (ticket #51).
    fn set_can_publish<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
        can_publish: bool,
    ) -> MediaFuture<'a, Result<(), String>>;

    /// Who is connected to any of `rooms` right now.
    fn participants<'a>(
        &'a self,
        rooms: &'a [String],
    ) -> MediaFuture<'a, Result<Vec<RoomParticipant>, String>>;
}

/// Which voice backend the server runs, chosen by `CARBONIS_VOICE_BACKEND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceBackendKind {
    /// The self-hosted LiveKit media server (the default; no third-party account).
    LiveKit,
    /// Cloudflare Realtime SFU with Realtime TURN.
    Cloudflare,
}

impl VoiceBackendKind {
    /// The name the protocol and the client use for this backend.
    pub fn as_str(self) -> &'static str {
        match self {
            VoiceBackendKind::LiveKit => "livekit",
            VoiceBackendKind::Cloudflare => "cloudflare",
        }
    }

    /// Parse `CARBONIS_VOICE_BACKEND`. Unset or empty means LiveKit; any other
    /// unknown value is an error, so a typo cannot silently pick a backend.
    pub fn from_env() -> Result<Self, String> {
        let raw = std::env::var("CARBONIS_VOICE_BACKEND").unwrap_or_default();
        match raw.trim() {
            "" | "livekit" => Ok(VoiceBackendKind::LiveKit),
            "cloudflare" => Ok(VoiceBackendKind::Cloudflare),
            other => Err(format!(
                "CARBONIS_VOICE_BACKEND must be \"livekit\" or \"cloudflare\", not {other:?}"
            )),
        }
    }
}

/// The self-hosted LiveKit backend.
pub struct LiveKitProvider {
    url: String,
    api_key: String,
    api_secret: String,
    http: reqwest::Client,
}

impl LiveKitProvider {
    /// Build the provider from the environment (see the module docs).
    pub fn from_env() -> Self {
        Self::new(
            &std::env::var("CARBONIS_VOICE_URL").unwrap_or_else(|_| "ws://localhost:7880".into()),
            &std::env::var("LIVEKIT_API_KEY").unwrap_or_else(|_| "devkey".into()),
            &std::env::var("LIVEKIT_API_SECRET").unwrap_or_else(|_| "secret".into()),
        )
    }

    /// Build the provider from explicit values (used by tests).
    pub fn new(url: &str, api_key: &str, api_secret: &str) -> Self {
        Self {
            url: url.into(),
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            http: reqwest::Client::new(),
        }
    }

    /// The HTTP base URL of the server's Twirp API: the same host as the
    /// WebSocket URL, with `ws` swapped for `http` and `wss` for `https`.
    fn http_url(&self) -> String {
        let base = if let Some(rest) = self.url.strip_prefix("wss://") {
            format!("https://{rest}")
        } else if let Some(rest) = self.url.strip_prefix("ws://") {
            format!("http://{rest}")
        } else {
            self.url.clone()
        };
        base.trim_end_matches('/').to_string()
    }

    /// Call one RoomService method with a short-lived token holding `grant`,
    /// and return the answer's body.
    async fn room_service(
        &self,
        method: &str,
        grant: serde_json::Value,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, String> {
        let now = now_secs();
        let token = sign_hs256(
            &self.api_secret,
            &serde_json::json!({
                "exp": now + 60,
                "iss": self.api_key,
                "nbf": now,
                "sub": "carbonis-server",
                "video": grant,
            }),
        );
        let resp = self
            .http
            .post(format!(
                "{}/twirp/livekit.RoomService/{method}",
                self.http_url()
            ))
            .timeout(ROOM_SERVICE_TIMEOUT)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(format!("media server answered {}", resp.status()))
        }
    }
}

/// How long the media server may take to answer a RoomService call.
const ROOM_SERVICE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The parts of LiveKit's RoomService answers the server reads.
#[derive(serde::Deserialize)]
struct ListRoomsAnswer {
    #[serde(default)]
    rooms: Vec<RoomInfo>,
}

#[derive(serde::Deserialize)]
struct RoomInfo {
    name: String,
}

#[derive(serde::Deserialize)]
struct ListParticipantsAnswer {
    #[serde(default)]
    participants: Vec<ParticipantInfo>,
}

#[derive(serde::Deserialize)]
struct ParticipantInfo {
    identity: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    tracks: Vec<TrackInfo>,
}

#[derive(serde::Deserialize)]
struct TrackInfo {
    #[serde(default)]
    source: String,
    #[serde(default)]
    muted: bool,
}

impl ParticipantInfo {
    fn into_participant(self, room: &str) -> RoomParticipant {
        let live = |source: &str| self.tracks.iter().any(|t| t.source == source && !t.muted);
        RoomParticipant {
            room: room.to_string(),
            muted: self
                .tracks
                .iter()
                .any(|t| t.source == "MICROPHONE" && t.muted),
            camera: live("CAMERA"),
            streaming: live("SCREEN_SHARE"),
            identity: self.identity,
        }
    }
}

impl MediaProvider for LiveKitProvider {
    fn url(&self) -> &str {
        &self.url
    }

    fn set_can_publish<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
        can_publish: bool,
    ) -> MediaFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let body = serde_json::json!({
                "room": room,
                "identity": identity,
                "permission": {
                    "canPublish": can_publish,
                    "canSubscribe": true,
                    "canPublishData": true,
                },
            });
            // The call needs an admin grant for the room.
            let grant = serde_json::json!({ "roomAdmin": true, "room": room });
            self.room_service("UpdateParticipant", grant, &body)
                .await
                .map(|_| ())
        })
    }

    fn participants<'a>(
        &'a self,
        rooms: &'a [String],
    ) -> MediaFuture<'a, Result<Vec<RoomParticipant>, String>> {
        Box::pin(async move {
            // LiveKit reads an empty list of names as "every room".
            if rooms.is_empty() {
                return Ok(Vec::new());
            }
            // Only rooms that are open are asked for their participants, so a
            // server with many idle voice channels costs one call.
            let open: ListRoomsAnswer = self
                .room_service(
                    "ListRooms",
                    serde_json::json!({ "roomList": true }),
                    &serde_json::json!({ "names": rooms }),
                )
                .await?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for room in open.rooms {
                let answer = self
                    .room_service(
                        "ListParticipants",
                        serde_json::json!({ "roomAdmin": true, "room": room.name }),
                        &serde_json::json!({ "room": room.name }),
                    )
                    .await;
                // The room may have closed since it was listed.
                let Ok(answer) = answer else { continue };
                let list: ListParticipantsAnswer =
                    answer.json().await.map_err(|e| e.to_string())?;
                out.extend(
                    list.participants
                        .into_iter()
                        .filter(|p| p.state != "DISCONNECTED")
                        .map(|p| p.into_participant(&room.name)),
                );
            }
            Ok(out)
        })
    }

    fn access_token(&self, grant: &ParticipantGrant) -> String {
        let now = now_secs();
        // LiveKit access tokens are HS256 JWTs. The claims are camelCase;
        // `video` carries the room grants the media server enforces.
        // `canPublishSources` restricts which track sources the member may
        // publish. The media server rejects any other source, so the Video
        // permission (camera) and the Stream grant (screen share and its
        // audio) are enforced by the media server itself (NFR-2): without
        // them a hand-crafted client cannot send that video even with a
        // valid token.
        let mut sources = Vec::new();
        if grant.can_publish {
            sources.push("microphone");
        }
        if grant.can_publish_video {
            sources.push("camera");
        }
        if grant.can_stream {
            sources.push("screen_share");
            sources.push("screen_share_audio");
        }
        let claims = serde_json::json!({
            "exp": now + TOKEN_TTL_SECS,
            "iss": self.api_key,
            "nbf": now,
            "sub": grant.identity,
            "name": grant.display_name,
            "video": {
                "room": grant.room,
                "roomJoin": true,
                "canPublish": grant.can_publish || grant.can_stream,
                "canPublishSources": sources,
                "canSubscribe": true,
                "canPublishData": true,
            },
        });
        sign_hs256(&self.api_secret, &claims)
    }
}

/// Stop a member being heard in the voice and stage rooms of `server_id`
/// (ticket #51). A member already connected keeps the publish grant from the
/// token they joined with, so when a timeout starts the media server is told
/// to take it away in every room of the server. A room the member is not in
/// answers "not found", which is expected and ignored.
pub async fn silence_timed_out_member(
    state: &crate::state::AppState,
    server_id: uuid::Uuid,
    user_id: uuid::Uuid,
) {
    use sqlx::Row;

    let rows = match sqlx::query(
        "SELECT id FROM channels WHERE server_id = ? AND kind IN ('voice', 'stage')",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("could not list voice rooms to silence a timed-out member: {e}");
            return;
        }
    };
    for row in rows {
        let Ok(room) = row.try_get::<String, _>("id") else {
            continue;
        };
        if let Err(e) = state
            .voice
            .set_can_publish(&room, &user_id.to_string(), false)
            .await
        {
            tracing::debug!("member {user_id} not silenced in room {room}: {e}");
        }
    }
}

/// How long an access token stays valid.
const TOKEN_TTL_SECS: i64 = 60 * 60 * 6;

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Sign a JSON payload as an HS256 JWT and return the compact token.
fn sign_hs256(secret: &str, claims: &serde_json::Value) -> String {
    let header = serde_json::json!({ "alg": "HS256", "typ": "JWT" });
    let signing_input = format!(
        "{}.{}",
        b64url(&serde_json::to_vec(&header).expect("header serializes")),
        b64url(&serde_json::to_vec(claims).expect("claims serialize")),
    );
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(signing_input.as_bytes());
    let signature = b64url(mac.finalize().into_bytes().as_slice());
    format!("{signing_input}.{signature}")
}

/// Base64url-encode without padding, as JWTs require.
fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_a_verifiable_hs256_jwt() {
        let provider = LiveKitProvider::new("ws://localhost:7880", "devkey", "topsecret");
        let grant = ParticipantGrant {
            identity: "user-1".into(),
            display_name: "Alice".into(),
            room: "room-1".into(),
            can_publish: true,
            can_publish_video: true,
            can_stream: false,
        };
        let token = provider.access_token(&grant);

        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWT has three dot-separated parts");

        // The header says HS256.
        let header: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(parts[0])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(header["alg"], "HS256");
        assert_eq!(header["typ"], "JWT");

        // The claims carry the identity, display name and room grants.
        let claims: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(parts[1])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["sub"], "user-1");
        assert_eq!(claims["name"], "Alice");
        assert_eq!(claims["iss"], "devkey");
        assert_eq!(claims["video"]["room"], "room-1");
        assert_eq!(claims["video"]["roomJoin"], true);
        assert_eq!(claims["video"]["canPublish"], true);
        assert_eq!(claims["video"]["canSubscribe"], true);
        // A member with Speak and Video may publish microphone and camera.
        assert_eq!(
            claims["video"]["canPublishSources"],
            serde_json::json!(["microphone", "camera"])
        );
        assert!(claims["exp"].as_i64().unwrap() > claims["nbf"].as_i64().unwrap());

        // The signature verifies with the same secret.
        let mut mac = Hmac::<Sha256>::new_from_slice(b"topsecret").unwrap();
        mac.update(format!("{}.{}", parts[0], parts[1]).as_bytes());
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(mac.finalize().into_bytes().as_slice());
        assert_eq!(parts[2], expected);

        // A wrong secret does not verify.
        let mut mac = Hmac::<Sha256>::new_from_slice(b"wrong").unwrap();
        mac.update(format!("{}.{}", parts[0], parts[1]).as_bytes());
        let wrong = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(mac.finalize().into_bytes().as_slice());
        assert_ne!(parts[2], wrong);
    }

    #[test]
    fn twirp_base_url_uses_the_same_host_over_http() {
        let ws = LiveKitProvider::new("ws://localhost:7880/", "devkey", "secret");
        assert_eq!(ws.http_url(), "http://localhost:7880");
        let wss = LiveKitProvider::new("wss://media.example.com", "devkey", "secret");
        assert_eq!(wss.http_url(), "https://media.example.com");
    }

    #[test]
    fn listen_only_token_cannot_publish() {
        let provider = LiveKitProvider::new("ws://localhost:7880", "devkey", "secret");
        let grant = ParticipantGrant {
            identity: "user-2".into(),
            display_name: "Bob".into(),
            room: "room-1".into(),
            can_publish: false,
            can_publish_video: false,
            can_stream: false,
        };
        let token = provider.access_token(&grant);
        let claims: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(token.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["video"]["canPublish"], false);
        assert_eq!(claims["video"]["canSubscribe"], true);
    }

    /// The publish sources a token grants, from its claims.
    fn granted_sources(token: &str) -> (bool, Vec<String>) {
        let claims: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(token.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        let sources = claims["video"]["canPublishSources"]
            .as_array()
            .expect("canPublishSources is a list")
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        (claims["video"]["canPublish"].as_bool().unwrap(), sources)
    }

    #[test]
    fn token_without_video_permission_cannot_publish_camera() {
        let provider = LiveKitProvider::new("ws://localhost:7880", "devkey", "secret");
        let grant = ParticipantGrant {
            identity: "user-3".into(),
            display_name: "Carol".into(),
            room: "room-1".into(),
            can_publish: true,
            can_publish_video: false,
            can_stream: false,
        };
        // The media server only allows the microphone source, so a
        // hand-crafted client cannot publish camera video (NFR-2).
        let (publish, sources) = granted_sources(&provider.access_token(&grant));
        assert!(publish);
        assert_eq!(sources, ["microphone"]);
    }

    #[test]
    fn screen_share_source_is_granted_only_with_stream_permission() {
        let provider = LiveKitProvider::new("ws://localhost:7880", "devkey", "secret");
        let grant = |can_stream: bool| ParticipantGrant {
            identity: "user-4".into(),
            display_name: "Dan".into(),
            room: "room-1".into(),
            can_publish: true,
            can_publish_video: false,
            can_stream,
        };

        let (_, allowed) = granted_sources(&provider.access_token(&grant(true)));
        assert!(allowed.iter().any(|s| s == "screen_share"));
        assert!(allowed.iter().any(|s| s == "screen_share_audio"));

        let (_, denied) = granted_sources(&provider.access_token(&grant(false)));
        assert_eq!(denied, ["microphone"]);
        assert!(!denied.iter().any(|s| s.starts_with("screen_share")));
    }
}
