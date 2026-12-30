//! The Cloudflare Realtime voice backend, client side (ticket #10).
//!
//! The server issues the join and holds every Cloudflare credential; this
//! module only does what a WebRTC client must do itself:
//!
//! - it opens one connection to Cloudflare for its own microphone (sendonly)
//!   and one per other member's microphone (recvonly);
//! - each connection's SDP offer goes to the server's `/voice/cloudflare`
//!   routes, which relay it to Cloudflare and return the answer;
//! - the TURN servers the server handed out are used for ICE, so the client
//!   never sees the Cloudflare app secret or the TURN API token.
//!
//! Remote audio plays through the platform audio device module, which the
//! voice task keeps alive, the same as for LiveKit.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use carbonis_protocol::{
    CloudflarePublisher, CloudflareSdp, CloudflareSubscribeRequest, IceServer,
};
use livekit::rtc_engine::lk_runtime::LkRuntime;
use livekit::webrtc::media_stream_track::MediaStreamTrack;
use livekit::webrtc::peer_connection::{IceGatheringState, OfferOptions, PeerConnection};
use livekit::webrtc::peer_connection_factory::{IceServer as RtcIceServer, RtcConfiguration};
use livekit::webrtc::rtp_transceiver::{RtpTransceiverDirection, RtpTransceiverInit};
use livekit::webrtc::session_description::{SdpType, SessionDescription};
use livekit::webrtc::MediaType;
use tokio::sync::mpsc;
use uuid::Uuid;

/// How often the server is asked which microphones are published.
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// How long ICE may take to gather candidates before the join fails.
const ICE_GATHER_TIMEOUT: Duration = Duration::from_secs(8);

/// What the client needs to reach the server's Cloudflare routes. The bearer
/// token is the member's Carbonis session token, not a Cloudflare credential.
#[derive(Clone, Debug)]
pub struct CloudflareLink {
    /// The server's base URL, e.g. `http://localhost:8080`.
    pub base_url: String,
    /// The member's Carbonis session token.
    pub auth: String,
    /// The server the voice channel belongs to.
    pub server_id: Uuid,
    /// The channel the call is in.
    pub channel_id: Uuid,
    /// TURN and STUN servers with short-lived credentials, from the join.
    pub ice_servers: Vec<IceServer>,
}

/// Which media backend a join connects to. Chosen by the server's response.
#[derive(Clone, Debug)]
pub enum VoiceMedia {
    /// The self-hosted LiveKit server, reached with the URL and token.
    LiveKit,
    /// The Cloudflare Realtime SFU, reached through the server's relay.
    Cloudflare(CloudflareLink),
}

/// One connection to another member's microphone.
struct Subscription {
    pc: PeerConnection,
}

/// A live Cloudflare call: our microphone upload and the other members'
/// microphones we listen to.
pub struct CloudflareCall {
    http: reqwest::Client,
    link: CloudflareLink,
    runtime: Arc<LkRuntime>,
    rtc_servers: Vec<RtcIceServer>,
    /// Our microphone upload connection; `None` for a listen-only member.
    publisher: Option<PeerConnection>,
    /// Our microphone track, kept so mute and push-to-talk can switch it.
    mic: Option<MediaStreamTrack>,
    /// Listening connections, keyed by (Cloudflare session, track name).
    subscriptions: HashMap<(String, String), Subscription>,
    /// The other members publishing a microphone, as the server last said.
    members: Vec<CloudflarePublisher>,
    /// Our own display name, for the participant list.
    display_name: String,
    deafened: bool,
    last_sync: Option<Instant>,
    /// Never sends: keeps the room-event channel open, so the voice task's
    /// event branch waits forever for a call (there are no room events).
    _events: mpsc::UnboundedSender<livekit::prelude::RoomEvent>,
}

impl CloudflareCall {
    /// Join: publish `mic` to Cloudflare (none for a listen-only member) and
    /// listen to the members who are already publishing.
    pub async fn join(
        link: CloudflareLink,
        mic: Option<MediaStreamTrack>,
        display_name: String,
        events: mpsc::UnboundedSender<livekit::prelude::RoomEvent>,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;
        let runtime = LkRuntime::instance();
        let rtc_servers: Vec<RtcIceServer> = link
            .ice_servers
            .iter()
            .map(|s| RtcIceServer {
                urls: s.urls.clone(),
                username: s.username.clone().unwrap_or_default(),
                password: s.credential.clone().unwrap_or_default(),
            })
            .collect();

        let publisher = match &mic {
            Some(track) => Some(publish(&http, &link, &runtime, &rtc_servers, track).await?),
            None => None,
        };

        let mut call = Self {
            http,
            link,
            runtime,
            rtc_servers,
            publisher,
            mic,
            subscriptions: HashMap::new(),
            members: Vec::new(),
            display_name,
            deafened: false,
            last_sync: None,
            _events: events,
        };
        call.sync().await?;
        Ok(call)
    }

    /// Mute or unmute our microphone track (manual mute and push-to-talk).
    pub fn set_mic_enabled(&self, enabled: bool) {
        if let Some(mic) = &self.mic {
            mic.set_enabled(enabled);
        }
    }

    /// Deafen or undeafen: disable or enable every remote audio track.
    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        self.apply_deafen();
    }

    /// Whether the server should be asked for the member list again.
    pub fn sync_due(&self) -> bool {
        self.last_sync.is_none_or(|at| at.elapsed() >= SYNC_EVERY)
    }

    /// Ask the server who publishes a microphone now, listen to new members
    /// and stop listening to members who left. Returns whether the member
    /// list changed.
    pub async fn sync(&mut self) -> Result<bool, String> {
        self.last_sync = Some(Instant::now());
        let path = "/publishers";
        let list: Vec<CloudflarePublisher> = get(&self.http, &self.link, path).await?;
        let changed = list.len() != self.members.len()
            || list.iter().any(|p| {
                !self
                    .members
                    .iter()
                    .any(|m| m.session_id == p.session_id && m.track_name == p.track_name)
            });

        // Stop listening to tracks that are gone.
        let gone: Vec<(String, String)> = self
            .subscriptions
            .keys()
            .filter(|(session, track)| {
                !list
                    .iter()
                    .any(|p| &p.session_id == session && &p.track_name == track)
            })
            .cloned()
            .collect();
        for key in gone {
            if let Some(sub) = self.subscriptions.remove(&key) {
                sub.pc.close();
            }
        }

        // Listen to new tracks. One failure does not stop the others; it is
        // retried on the next sync.
        for publisher in &list {
            let key = (publisher.session_id.clone(), publisher.track_name.clone());
            if self.subscriptions.contains_key(&key) {
                continue;
            }
            match self.subscribe(publisher).await {
                Ok(sub) => {
                    self.subscriptions.insert(key, sub);
                }
                Err(err) => {
                    tracing::warn!(%err, member = %publisher.display_name, "could not listen to a member");
                }
            }
        }
        self.apply_deafen();
        self.members = list;
        Ok(changed)
    }

    /// The other members publishing a microphone, as the server last listed
    /// them, with their display names.
    pub fn members(&self) -> &[CloudflarePublisher] {
        &self.members
    }

    /// Our own display name.
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    /// Leave: close the connections and tell the server.
    pub async fn leave(mut self) {
        for (_, sub) in self.subscriptions.drain() {
            sub.pc.close();
        }
        if let Some(publisher) = &self.publisher {
            publisher.close();
        }
        let url = format!(
            "{}/api/servers/{}/channels/{}/voice/cloudflare",
            self.link.base_url.trim_end_matches('/'),
            self.link.server_id,
            self.link.channel_id,
        );
        if let Err(err) = self
            .http
            .delete(url)
            .bearer_auth(&self.link.auth)
            .send()
            .await
        {
            tracing::warn!(%err, "telling the server we left the voice channel failed");
        }
    }

    async fn subscribe(&self, publisher: &CloudflarePublisher) -> Result<Subscription, String> {
        let pc = new_connection(&self.runtime, &self.rtc_servers)?;
        pc.add_transceiver_for_media(
            MediaType::Audio,
            RtpTransceiverInit {
                direction: RtpTransceiverDirection::RecvOnly,
                stream_ids: Vec::new(),
                send_encodings: Vec::new(),
            },
        )
        .map_err(|e| e.to_string())?;
        let offer = negotiate_offer(&pc).await?;
        let answer: CloudflareSdp = post(
            &self.http,
            &self.link,
            "/subscribe",
            &CloudflareSubscribeRequest {
                session_id: publisher.session_id.clone(),
                track_name: publisher.track_name.clone(),
                sdp: offer,
            },
        )
        .await?;
        pc.set_remote_description(parse_answer(&answer.sdp)?)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Subscription { pc })
    }

    /// Apply the deafen flag to every remote audio track, including tracks
    /// that arrived after the flag was set.
    fn apply_deafen(&self) {
        for sub in self.subscriptions.values() {
            for receiver in sub.pc.receivers() {
                if let Some(track) = receiver.track() {
                    track.set_enabled(!self.deafened);
                }
            }
        }
    }
}

/// Publish a microphone track: one sendonly connection, negotiated with the
/// server's relay.
async fn publish(
    http: &reqwest::Client,
    link: &CloudflareLink,
    runtime: &LkRuntime,
    ice_servers: &[RtcIceServer],
    track: &MediaStreamTrack,
) -> Result<PeerConnection, String> {
    let pc = new_connection(runtime, ice_servers)?;
    pc.add_transceiver(
        track.clone(),
        RtpTransceiverInit {
            direction: RtpTransceiverDirection::SendOnly,
            stream_ids: Vec::new(),
            send_encodings: Vec::new(),
        },
    )
    .map_err(|e| e.to_string())?;
    let offer = negotiate_offer(&pc).await?;
    let answer: CloudflareSdp = post(http, link, "/publish", &CloudflareSdp { sdp: offer }).await?;
    pc.set_remote_description(parse_answer(&answer.sdp)?)
        .await
        .map_err(|e| e.to_string())?;
    Ok(pc)
}

/// A connection with the given ICE servers, from the shared WebRTC factory
/// that the platform audio device module belongs to.
fn new_connection(
    runtime: &LkRuntime,
    ice_servers: &[RtcIceServer],
) -> Result<PeerConnection, String> {
    let mut config = RtcConfiguration::default();
    config.ice_servers = ice_servers.to_vec();
    runtime
        .pc_factory()
        .create_peer_connection(config)
        .map_err(|e| format!("WebRTC connection: {e}"))
}

/// Create an offer, set it locally, and wait until its candidates are in, so
/// the offer sent to Cloudflare carries them (Cloudflare takes no trickle).
async fn negotiate_offer(pc: &PeerConnection) -> Result<String, String> {
    let offer = pc
        .create_offer(OfferOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    pc.set_local_description(offer)
        .await
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    while pc.ice_gathering_state() != IceGatheringState::Complete {
        if started.elapsed() > ICE_GATHER_TIMEOUT {
            return Err("gathering network candidates timed out".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    pc.current_local_description()
        .map(|d| d.to_string())
        .ok_or_else(|| "no local description".to_string())
}

fn parse_answer(sdp: &str) -> Result<SessionDescription, String> {
    SessionDescription::parse(sdp, SdpType::Answer).map_err(|e| format!("{e}"))
}

/// GET a Cloudflare-route JSON document from the server.
async fn get<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    link: &CloudflareLink,
    path: &str,
) -> Result<T, String> {
    let url = route_url(link, path);
    let resp = http
        .get(url)
        .bearer_auth(&link.auth)
        .send()
        .await
        .map_err(|e| format!("connection to the server failed: {e}"))?;
    decode(resp).await
}

/// POST a JSON body to a Cloudflare-route and decode the answer.
async fn post<Req: serde::Serialize, T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    link: &CloudflareLink,
    path: &str,
    body: &Req,
) -> Result<T, String> {
    let url = route_url(link, path);
    let resp = http
        .post(url)
        .bearer_auth(&link.auth)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("connection to the server failed: {e}"))?;
    decode(resp).await
}

/// Decode a route's answer; a refusal carries the server's message.
async fn decode<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T, String> {
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(message);
    }
    resp.json().await.map_err(|e| e.to_string())
}

fn route_url(link: &CloudflareLink, path: &str) -> String {
    format!(
        "{}/api/servers/{}/channels/{}/voice/cloudflare{}",
        link.base_url.trim_end_matches('/'),
        link.server_id,
        link.channel_id,
        path,
    )
}
