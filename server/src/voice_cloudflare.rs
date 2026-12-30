//! The Cloudflare Realtime voice backend (ticket #10).
//!
//! Cloudflare Realtime is an SFU. Each participant opens one WebRTC connection
//! to Cloudflare, pushes its microphone as a track of a Cloudflare session,
//! and pulls the other participants' tracks into its own connection. The
//! Cloudflare HTTP API (authenticated with the app secret) creates sessions
//! and attaches tracks by exchanging SDP.
//!
//! The server keeps that API behind its own routes:
//!
//! - the client never sees the app secret or the TURN API token. The server
//!   calls the API with them and hands the client only SDP and the short-lived
//!   TURN credentials the client needs to reach Cloudflare;
//! - every route goes through the same join checks as LiveKit
//!   ([`crate::routes::voice_access`]): Connect, not timed out, the channel is
//!   a voice or stage channel. Publishing also needs the `can_publish` verdict,
//!   and pulling only ever attaches a microphone published in the same channel,
//!   so a caller cannot reach arbitrary Cloudflare sessions.
//!
//! Configuration (environment variables; all are required for this backend):
//!   CARBONIS_VOICE_BACKEND        `cloudflare`
//!   CLOUDFLARE_REALTIME_APP_ID    the Realtime app id
//!   CLOUDFLARE_REALTIME_APP_SECRET the Realtime app secret (sent as a bearer token)
//!   CLOUDFLARE_TURN_KEY_ID        the Realtime TURN key id
//!   CLOUDFLARE_TURN_KEY_API_TOKEN the TURN key's API token (bearer token)
//!   CLOUDFLARE_REALTIME_API_URL   optional; default https://rtc.live.cloudflare.com
//!
//! Missing variables stop the server at startup with the names listed. Wrong
//! credentials are reported when a member joins: the join answers 503 and says
//! which variables to check.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use carbonis_protocol::{
    CloudflarePublisher, CloudflareSdp, CloudflareSubscribeRequest, IceServer,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    auth::AuthUser,
    error::{AppError, Result},
    routes::{parse_uuid, voice_access},
    state::AppState,
};

/// The public Cloudflare Realtime API base, unless overridden.
pub const DEFAULT_API_URL: &str = "https://rtc.live.cloudflare.com";

/// The track name every published microphone uses.
const MIC_TRACK: &str = "mic";

/// How long the TURN credentials stay valid, in seconds (one day).
const TURN_TTL_SECS: u64 = 86_400;

/// Names the operator must check when the app credentials are refused.
const APP_CREDENTIAL_VARS: &str = "CLOUDFLARE_REALTIME_APP_ID and CLOUDFLARE_REALTIME_APP_SECRET";
/// Names the operator must check when the TURN credentials are refused.
const TURN_CREDENTIAL_VARS: &str = "CLOUDFLARE_TURN_KEY_ID and CLOUDFLARE_TURN_KEY_API_TOKEN";

/// The Cloudflare configuration read from the environment. The secrets are
/// never serialized or logged; this type deliberately has no `Debug` impl.
#[derive(Clone)]
pub struct CloudflareConfig {
    pub api_url: String,
    pub app_id: String,
    pub app_secret: String,
    pub turn_key_id: String,
    pub turn_api_token: String,
}

impl CloudflareConfig {
    /// Read the configuration from the environment (see the module docs).
    /// Returns an error naming every missing variable.
    pub fn from_env() -> std::result::Result<Self, String> {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let required = [
            "CLOUDFLARE_REALTIME_APP_ID",
            "CLOUDFLARE_REALTIME_APP_SECRET",
            "CLOUDFLARE_TURN_KEY_ID",
            "CLOUDFLARE_TURN_KEY_API_TOKEN",
        ];
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|name| read(name).is_none())
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "voice backend \"cloudflare\" needs these environment variables, which are not set: {}",
                missing.join(", ")
            ));
        }
        let api_url = read("CLOUDFLARE_REALTIME_API_URL")
            .unwrap_or_else(|| DEFAULT_API_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        Ok(Self {
            api_url,
            app_id: read("CLOUDFLARE_REALTIME_APP_ID").unwrap_or_default(),
            app_secret: read("CLOUDFLARE_REALTIME_APP_SECRET").unwrap_or_default(),
            turn_key_id: read("CLOUDFLARE_TURN_KEY_ID").unwrap_or_default(),
            turn_api_token: read("CLOUDFLARE_TURN_KEY_API_TOKEN").unwrap_or_default(),
        })
    }
}

/// Thin client for the Cloudflare Realtime and TURN HTTP APIs.
pub struct CloudflareRealtime {
    config: CloudflareConfig,
    http: reqwest::Client,
}

impl CloudflareRealtime {
    pub fn new(config: CloudflareConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build HTTP client");
        Self { config, http }
    }

    /// Create a new Cloudflare session for one participant.
    pub async fn create_session(&self) -> Result<String> {
        let url = self.app_url("/sessions/new");
        let req = self.http.post(url).bearer_auth(&self.config.app_secret);
        let text = send(req, APP_CREDENTIAL_VARS).await?;
        let body = parse_json(&text)?;
        body["sessionId"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                AppError::MediaFailed("Cloudflare Realtime returned no session id".into())
            })
    }

    /// Publish the caller's microphone: attach it to the caller's session with
    /// the SDP offer and return the SDP answer.
    pub async fn push(&self, session_id: &str, offer_sdp: &str) -> Result<String> {
        let mid = first_mid(offer_sdp)?;
        let body = json!({
            "sessionDescription": { "type": "offer", "sdp": offer_sdp },
            "tracks": [{ "location": "local", "trackName": MIC_TRACK, "mid": mid }],
        });
        self.tracks_new(session_id, &body).await
    }

    /// Subscribe to another participant's published microphone: attach the
    /// remote track to the caller's session and return the SDP answer.
    pub async fn pull(
        &self,
        session_id: &str,
        publisher_session_id: &str,
        track_name: &str,
        offer_sdp: &str,
    ) -> Result<String> {
        let mid = first_mid(offer_sdp)?;
        let body = json!({
            "sessionDescription": { "type": "offer", "sdp": offer_sdp },
            "tracks": [{
                "location": "remote",
                "sessionId": publisher_session_id,
                "trackName": track_name,
                "mid": mid,
            }],
        });
        self.tracks_new(session_id, &body).await
    }

    /// Stop one track of a session (best effort on leave).
    pub async fn close_track(&self, session_id: &str, mid: &str) -> Result<()> {
        let url = self.app_url(&format!("/sessions/{session_id}/tracks/close"));
        let body = json!({ "tracks": [{ "mid": mid }], "force": true });
        let req = self
            .http
            .put(url)
            .bearer_auth(&self.config.app_secret)
            .json(&body);
        send(req, APP_CREDENTIAL_VARS).await?;
        Ok(())
    }

    /// Short-lived TURN credentials for the client's WebRTC connection. The
    /// TURN API token itself never leaves the server.
    pub async fn turn_credentials(&self) -> Result<Vec<IceServer>> {
        let url = format!(
            "{}/v1/turn/keys/{}/credentials/generate",
            self.config.api_url, self.config.turn_key_id
        );
        let req = self
            .http
            .post(url)
            .bearer_auth(&self.config.turn_api_token)
            .json(&json!({ "ttl": TURN_TTL_SECS }));
        let text = send(req, TURN_CREDENTIAL_VARS).await?;
        let body = parse_json(&text)?;
        let ice = &body["iceServers"];
        let entries: Vec<Value> = match ice {
            Value::Array(items) => items.clone(),
            Value::Object(_) => vec![ice.clone()],
            _ => {
                return Err(AppError::MediaFailed(
                    "Cloudflare TURN returned no ICE servers".into(),
                ))
            }
        };
        let servers = entries
            .iter()
            .map(|entry| IceServer {
                urls: match &entry["urls"] {
                    Value::String(url) => vec![url.clone()],
                    Value::Array(urls) => urls
                        .iter()
                        .filter_map(|u| u.as_str().map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                },
                username: entry["username"].as_str().map(str::to_string),
                credential: entry["credential"].as_str().map(str::to_string),
            })
            .filter(|server| !server.urls.is_empty())
            .collect();
        Ok(servers)
    }

    async fn tracks_new(&self, session_id: &str, body: &Value) -> Result<String> {
        let url = self.app_url(&format!("/sessions/{session_id}/tracks/new"));
        let req = self
            .http
            .post(url)
            .bearer_auth(&self.config.app_secret)
            .json(body);
        let text = send(req, APP_CREDENTIAL_VARS).await?;
        let answer = parse_json(&text)?;
        answer["sessionDescription"]["sdp"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                AppError::MediaFailed("Cloudflare Realtime returned no SDP answer".into())
            })
    }

    fn app_url(&self, path: &str) -> String {
        format!(
            "{}/v1/apps/{}{}",
            self.config.api_url, self.config.app_id, path
        )
    }
}

/// Send one request. A refused credential is a configuration problem and is
/// reported as 503 naming the variables to check; anything else is 502.
async fn send(req: reqwest::RequestBuilder, credential_vars: &str) -> Result<String> {
    let resp = req.send().await.map_err(|e| {
        tracing::warn!(error = %e, "Cloudflare Realtime request failed");
        AppError::MediaFailed("Cloudflare Realtime is unreachable".into())
    })?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(AppError::MediaUnavailable(format!(
            "Cloudflare Realtime rejected the credentials (HTTP {}); check {credential_vars}",
            status.as_u16()
        )));
    }
    let text = resp.text().await.map_err(|_| {
        AppError::MediaFailed("Cloudflare Realtime sent an unreadable response".into())
    })?;
    if !status.is_success() {
        tracing::warn!(status = status.as_u16(), body = %text.chars().take(300).collect::<String>(), "Cloudflare Realtime error");
        return Err(AppError::MediaFailed(format!(
            "Cloudflare Realtime returned HTTP {}",
            status.as_u16()
        )));
    }
    Ok(text)
}

fn parse_json(text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|_| {
        AppError::MediaFailed("Cloudflare Realtime sent a response that is not JSON".into())
    })
}

/// The media-section id (`a=mid:`) of the first m-line in an SDP offer. The
/// track is attached to that section.
fn first_mid(sdp: &str) -> Result<String> {
    sdp.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("a=mid:"))
        .map(|mid| mid.trim().to_string())
        .filter(|mid| !mid.is_empty())
        .ok_or_else(|| AppError::BadRequest("the SDP offer has no media section".into()))
}

/// A microphone published by a participant in a voice channel.
#[derive(Clone, Debug)]
pub struct PublishedTrack {
    pub user_id: Uuid,
    pub display_name: String,
    pub session_id: String,
    pub track_name: String,
    pub mid: String,
}

/// The Cloudflare backend's live state: which Cloudflare session each member
/// joined with, and which microphones are published in each channel. It lives
/// in memory; a restart clears it, and members rejoin.
pub struct CloudflareVoice {
    pub api: CloudflareRealtime,
    /// (channel, user) to the Cloudflare session the user joined with.
    joined: Mutex<HashMap<(Uuid, Uuid), String>>,
    /// channel to the microphones published in it, by user.
    published: Mutex<HashMap<Uuid, HashMap<Uuid, PublishedTrack>>>,
}

impl CloudflareVoice {
    pub fn new(api: CloudflareRealtime) -> Self {
        Self {
            api,
            joined: Mutex::default(),
            published: Mutex::default(),
        }
    }

    /// Record a fresh join. A member who joins a channel leaves any other
    /// channel and drops their earlier publication.
    pub fn join(&self, channel_id: Uuid, user_id: Uuid, session_id: String) {
        self.joined
            .lock()
            .unwrap()
            .retain(|(_, user), _| *user != user_id);
        self.published
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|tracks| {
                tracks.remove(&user_id);
            });
        self.joined
            .lock()
            .unwrap()
            .insert((channel_id, user_id), session_id);
    }

    /// The Cloudflare session the user joined this channel with, if any.
    pub fn session_for(&self, channel_id: Uuid, user_id: Uuid) -> Option<String> {
        self.joined
            .lock()
            .unwrap()
            .get(&(channel_id, user_id))
            .cloned()
    }

    fn publish(&self, channel_id: Uuid, track: PublishedTrack) {
        self.published
            .lock()
            .unwrap()
            .entry(channel_id)
            .or_default()
            .insert(track.user_id, track);
    }

    /// The microphones published in a channel by everyone but `user_id`.
    fn publishers(&self, channel_id: Uuid, user_id: Uuid) -> Vec<PublishedTrack> {
        self.published
            .lock()
            .unwrap()
            .get(&channel_id)
            .map(|tracks| {
                tracks
                    .values()
                    .filter(|t| t.user_id != user_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The published microphone with this session and track name in a channel.
    fn published_track(
        &self,
        channel_id: Uuid,
        session_id: &str,
        track_name: &str,
    ) -> Option<PublishedTrack> {
        self.published
            .lock()
            .unwrap()
            .get(&channel_id)
            .and_then(|tracks| {
                tracks
                    .values()
                    .find(|t| t.session_id == session_id && t.track_name == track_name)
                    .cloned()
            })
    }

    /// Forget the member's join and publication in a channel, returning the
    /// published track if there was one.
    fn leave(&self, channel_id: Uuid, user_id: Uuid) -> Option<PublishedTrack> {
        self.joined.lock().unwrap().remove(&(channel_id, user_id));
        self.published
            .lock()
            .unwrap()
            .get_mut(&channel_id)
            .and_then(|tracks| tracks.remove(&user_id))
    }
}

/// The Cloudflare backend, or a 404 when the server runs another backend.
fn cloudflare(state: &AppState) -> Result<&CloudflareVoice> {
    state.cloudflare.as_deref().ok_or(AppError::NotFound)
}

/// Requires a join first: the caller must hold a Cloudflare session in this
/// channel, which only the voice-token route creates after the checks.
fn joined_session(cf: &CloudflareVoice, channel_id: Uuid, user_id: Uuid) -> Result<String> {
    cf.session_for(channel_id, user_id)
        .ok_or_else(|| AppError::Denied("join the voice channel before using its media".into()))
}

/// POST /api/servers/{id}/channels/{channel_id}/voice/cloudflare/publish
///
/// Push the caller's microphone. Refused unless the caller may publish audio
/// in this channel (Speak, or a stage speaker) — the same verdict the LiveKit
/// token carries.
pub async fn publish(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<CloudflareSdp>,
) -> Result<Json<CloudflareSdp>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let cf = cloudflare(&state)?;
    let can_publish = voice_access(&state, user.id, server_id, channel_id)
        .await?
        .can_publish;
    if !can_publish {
        return Err(AppError::Denied(
            "you may not publish audio in this channel".into(),
        ));
    }
    let session_id = joined_session(cf, channel_id, user.id)?;
    let answer = cf.api.push(&session_id, &body.sdp).await?;
    let mid = first_mid(&body.sdp)?;
    cf.publish(
        channel_id,
        PublishedTrack {
            user_id: user.id,
            display_name: user.username.clone(),
            session_id,
            track_name: MIC_TRACK.into(),
            mid,
        },
    );
    Ok(Json(CloudflareSdp { sdp: answer }))
}

/// GET /api/servers/{id}/channels/{channel_id}/voice/cloudflare/publishers
///
/// The microphones other members publish in this channel, so the client can
/// attach them. Only members who may connect and have joined see them.
pub async fn publishers(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<CloudflarePublisher>>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let cf = cloudflare(&state)?;
    voice_access(&state, user.id, server_id, channel_id).await?;
    joined_session(cf, channel_id, user.id)?;
    let list = cf
        .publishers(channel_id, user.id)
        .into_iter()
        .map(|t| CloudflarePublisher {
            user_id: t.user_id,
            display_name: t.display_name,
            session_id: t.session_id,
            track_name: t.track_name,
        })
        .collect();
    Ok(Json(list))
}

/// POST /api/servers/{id}/channels/{channel_id}/voice/cloudflare/subscribe
///
/// Attach another member's published microphone to the caller's connection.
/// Refused unless that exact track is published in this channel by someone
/// else.
pub async fn subscribe(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
    Json(body): Json<CloudflareSubscribeRequest>,
) -> Result<Json<CloudflareSdp>> {
    let server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let cf = cloudflare(&state)?;
    voice_access(&state, user.id, server_id, channel_id).await?;
    let own_session = joined_session(cf, channel_id, user.id)?;
    let track = cf
        .published_track(channel_id, &body.session_id, &body.track_name)
        .filter(|t| t.user_id != user.id)
        .ok_or_else(|| AppError::Denied("that track is not published in this channel".into()))?;
    let answer = cf
        .api
        .pull(
            &own_session,
            &track.session_id,
            &track.track_name,
            &body.sdp,
        )
        .await?;
    Ok(Json(CloudflareSdp { sdp: answer }))
}

/// DELETE /api/servers/{id}/channels/{channel_id}/voice/cloudflare
///
/// Leave the channel: stop the caller's published microphone and forget the
/// join. Always allowed for the caller's own state.
pub async fn leave(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, channel_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let _server_id = parse_uuid(&id)?;
    let channel_id = parse_uuid(&channel_id)?;
    let cf = cloudflare(&state)?;
    if let Some(track) = cf.leave(channel_id, user.id) {
        // Best effort: the session expires on Cloudflare's side anyway.
        if let Err(e) = cf.api.close_track(&track.session_id, &track.mid).await {
            tracing::warn!(error = %e, "closing the Cloudflare track failed");
        }
    }
    Ok(StatusCode::NO_CONTENT)
}
