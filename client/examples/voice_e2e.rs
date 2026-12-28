//! End-to-end voice smoke test (manual, needs a running media server and
//! Carbonis server): connects two participants to one voice room, publishes a
//! microphone track from the first, and prints what the second sees — the
//! participant list, the remote track, and the effect of muting.
//!
//! Usage: `cargo run -p carbonis-client --example voice_e2e -- <url> <token1> <token2>`

use std::time::Duration;

use livekit::prelude::*;
use livekit::PlatformAudio;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: voice_e2e <url> <token1> <token2>");
        std::process::exit(2);
    }
    let url = &args[1];

    // Participant 1: publishes a microphone track.
    let audio1 = PlatformAudio::new().expect("audio device");
    let mic = LocalAudioTrack::create_audio_track("mic", audio1.rtc_source());
    let mut opts1 = RoomOptions::default();
    let publish = TrackPublishOptions {
        source: TrackSource::Microphone,
        ..Default::default()
    };
    opts1.publish_tracks = vec![(LocalTrack::Audio(mic), publish)];
    let (room1, mut events1) = Room::connect(url, &args[2], opts1)
        .await
        .expect("participant 1 connect");

    // Participant 2: listens only.
    let (room2, mut events2) = Room::connect(url, &args[3], RoomOptions::default())
        .await
        .expect("participant 2 connect");

    // Drain events so the SDK keeps processing.
    tokio::spawn(async move { while events1.recv().await.is_some() {} });
    tokio::spawn(async move { while events2.recv().await.is_some() {} });

    // Wait for the rooms to settle.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let report = |label: &str, room: &Room| {
        println!("--- {label} ---");
        println!("local: {}", room.local_participant().name());
        for p in room.remote_participants().values() {
            let tracks: Vec<String> = p
                .track_publications()
                .values()
                .map(|t| {
                    format!(
                        "{}{}{}",
                        if t.kind() == TrackKind::Audio {
                            "audio"
                        } else {
                            "video"
                        },
                        if t.is_muted() { " (muted)" } else { "" },
                        if t.is_enabled() { "" } else { " (disabled)" },
                    )
                })
                .collect();
            println!(
                "remote: {} speaking={} tracks=[{}]",
                p.name(),
                p.is_speaking(),
                tracks.join(", ")
            );
        }
    };

    report("bob sees (alice publishing)", &room2);

    // Alice mutes: bob should see the track as muted.
    for pub_ in room1.local_participant().track_publications().values() {
        if pub_.kind() == TrackKind::Audio {
            pub_.mute();
        }
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    report("bob sees (alice muted)", &room2);

    // Bob deafens: his remote audio track is disabled.
    for p in room2.remote_participants().values() {
        for pub_ in p.track_publications().values() {
            if pub_.kind() == TrackKind::Audio {
                pub_.set_enabled(false);
            }
        }
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    report("bob sees (bob deafened)", &room2);

    // Leaving removes the participant.
    room1.close().await.ok();
    tokio::time::sleep(Duration::from_secs(2)).await;
    report("bob sees (alice left)", &room2);

    room2.close().await.ok();
    println!("E2E OK");
}
