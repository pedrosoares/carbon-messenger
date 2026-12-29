//! A sample Carbonis bot: it connects with its bot token, listens for
//! messages over the live WebSocket and replies in the same channel through
//! the HTTP API.
//!
//! Setup:
//!
//! 1. Sign in to Carbonis and create a bot (see the Developer API section of
//!    the README), then add it to your server.
//! 2. Run this bot with its token:
//!
//! ```sh
//! CARBONIS_URL=http://localhost:8080 CARBONIS_BOT_TOKEN=<token> \
//!   cargo run -p carbonis-sample-bot
//! ```
//!
//! It also registers two slash commands, `/echo` and `/roll`, and answers
//! them when someone runs one.
//!
//! The bot echoes every message it sees: "echo: <content>". It only ever
//! receives messages from servers it is a member of, and the server refuses
//! any post its roles do not allow — the bot is limited like any member.

use std::collections::BTreeMap;

use carbonis_protocol::{
    CommandDefinition, CommandOption, CommandOptionKind, InteractionReplyRequest, Message,
    OptionValue, RegisterCommandsRequest, SendMessageRequest, ServerEvent,
};
use futures_util::StreamExt;
use uuid::Uuid;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let base_url = std::env::var("CARBONIS_URL").unwrap_or_else(|_| "http://localhost:8080".into());
    let token =
        std::env::var("CARBONIS_BOT_TOKEN").expect("set CARBONIS_BOT_TOKEN to your bot token");

    // Reconnect forever: a dropped connection (or a token reset) is retried.
    // After a token reset the old token is refused, so the loop keeps
    // retrying until the operator restarts the bot with the new token.
    loop {
        match run(&base_url, &token).await {
            Ok(()) => tracing::info!("connection closed"),
            Err(err) => tracing::warn!("connection failed: {err}"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

async fn run(base_url: &str, token: &str) -> Result<(), Box<dyn std::error::Error>> {
    // The WebSocket endpoint speaks ws:// (or wss:// for https servers).
    let ws_base = base_url
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let ws_url = format!("{ws_base}/api/ws?token={token}");
    let (mut socket, _) = tokio_tungstenite::connect_async(&ws_url).await?;
    tracing::info!("connected to {base_url}");

    let http = reqwest::Client::new();
    let mut bot_id: Option<Uuid> = None;

    while let Some(msg) = socket.next().await {
        let Ok(tokio_tungstenite::tungstenite::Message::Text(text)) = msg else {
            continue;
        };
        let event: ServerEvent = serde_json::from_str(text.as_str())?;

        match event {
            ServerEvent::Ready => {
                // Ask the server who we are, so we can ignore our own messages.
                let me: carbonis_protocol::User = http
                    .get(format!("{base_url}/api/me"))
                    .bearer_auth(token)
                    .send()
                    .await?
                    .json()
                    .await?;
                bot_id = Some(me.id);
                tracing::info!("logged in as {}", me.username);
                register_commands(&http, base_url, token).await?;
            }
            ServerEvent::CommandInvoked {
                interaction_id,
                command,
                options,
                username,
                ..
            } => {
                let body = InteractionReplyRequest {
                    content: answer(&command, &options, &username),
                };
                let response = http
                    .post(format!(
                        "{base_url}/api/interactions/{interaction_id}/reply"
                    ))
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await?;
                if !response.status().is_success() {
                    tracing::warn!("could not answer /{command}: {}", response.status());
                }
            }
            ServerEvent::MessageCreated {
                server_id,
                channel_id,
                message,
                ..
            } => {
                // Never reply to ourselves.
                if Some(message.author_id) == bot_id {
                    continue;
                }
                reply(&http, base_url, token, server_id, channel_id, &message).await?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Tell the server which commands this bot offers. This replaces the list, so
/// it is safe to do on every connection.
async fn register_commands(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let option = |name: &str, description: &str, kind, required| CommandOption {
        name: name.into(),
        description: description.into(),
        kind,
        required,
    };
    let body = RegisterCommandsRequest {
        commands: vec![
            CommandDefinition {
                name: "echo".into(),
                description: "Repeat some text".into(),
                options: vec![option(
                    "text",
                    "What to repeat",
                    CommandOptionKind::String,
                    true,
                )],
            },
            CommandDefinition {
                name: "roll".into(),
                description: "Roll a die".into(),
                options: vec![option(
                    "sides",
                    "Number of sides (default 6)",
                    CommandOptionKind::Integer,
                    false,
                )],
            },
        ],
    };
    http.put(format!("{base_url}/api/bots/@me/commands"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// The text the bot answers a command with.
fn answer(command: &str, options: &BTreeMap<String, OptionValue>, username: &str) -> String {
    match (command, options.get("text"), options.get("sides")) {
        ("echo", Some(OptionValue::String(text)), _) => format!("echo: {text}"),
        ("roll", _, sides) => {
            let sides = match sides {
                Some(OptionValue::Integer(n)) if *n > 1 => *n as u128,
                _ => 6,
            };
            // The clock is random enough for a sample die.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{username} rolled {} (1-{sides})", now / 1000 % sides + 1)
        }
        _ => format!("I don't know /{command}"),
    }
}

/// Post the bot's reply into the channel the message came from. The server
/// enforces the bot's permissions: if its roles do not allow posting here,
/// the request is refused and we just log it.
async fn reply(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    server_id: Uuid,
    channel_id: Uuid,
    message: &Message,
) -> Result<(), Box<dyn std::error::Error>> {
    let url = format!("{base_url}/api/servers/{server_id}/channels/{channel_id}/messages");
    let body = SendMessageRequest {
        content: format!("echo: {}", message.content),
        reply_to: None,
        attachment_ids: Vec::new(),
    };
    let response = http
        .post(&url)
        .bearer_auth(token)
        .json(&body)
        .send()
        .await?;
    if response.status().is_success() {
        tracing::info!("replied in channel {channel_id}");
    } else {
        tracing::warn!(
            "could not reply in channel {channel_id}: {}",
            response.status()
        );
    }
    Ok(())
}
