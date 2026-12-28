//! Slash commands (ticket #35), part of the developer API for bots.
//!
//! A bot registers its commands with `PUT /api/bots/@me/commands`. A user
//! lists the ones usable in a channel and runs one; the server hands it to the
//! bot over its live connection as [`ServerEvent::CommandInvoked`] and holds
//! the user's request open until the bot answers with
//! `POST /api/interactions/{id}/reply`, or the time limit passes.
//!
//! Both sides need the right to post in the channel: the user to run the
//! command, the bot to be offered and to answer. The answer is posted as an
//! ordinary message from the bot, through the same path as any other.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Mutex, MutexGuard},
};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post, put},
    Json, Router,
};
use carbonis_protocol::{
    CommandDefinition, CommandOptionKind, InteractionReplyRequest, InvokeCommandRequest, Message,
    OptionValue, RegisterCommandsRequest, SendMessageRequest, ServerEvent, SlashCommand,
};
use sqlx::Row;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{
    auth::AuthUser,
    error::{AppError, Result},
    permissions::{self, Action},
    routes,
    state::AppState,
};

const MAX_COMMANDS: usize = 50;
const MAX_OPTIONS: usize = 10;
const MAX_NAME_LEN: usize = 32;
const MAX_DESCRIPTION_LEN: usize = 100;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/bots/@me/commands", put(register_commands))
        .route(
            "/api/servers/{server_id}/channels/{channel_id}/commands",
            get(list_commands).post(invoke_command),
        )
        .route("/api/interactions/{interaction_id}/reply", post(reply))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// pending interactions
// ---------------------------------------------------------------------------

/// What the waiting user is told: the bot's message, or why it was refused.
type Answer = std::result::Result<Message, String>;

struct Pending {
    bot_id: Uuid,
    server_id: Uuid,
    channel_id: Uuid,
    answer: oneshot::Sender<Answer>,
}

/// The commands waiting for their bot. Each can be answered once.
#[derive(Default)]
pub struct Interactions(Mutex<HashMap<Uuid, Pending>>);

impl Interactions {
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, Pending>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claim an interaction for answering. Only the bot it was sent to can.
    fn take(&self, id: Uuid, bot_id: Uuid) -> Option<Pending> {
        let mut map = self.lock();
        if map.get(&id)?.bot_id != bot_id {
            return None;
        }
        map.remove(&id)
    }
}

/// Removes the interaction when the user's request ends, however it ends.
struct Forget<'a>(&'a Interactions, Uuid);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

// ---------------------------------------------------------------------------
// registration
// ---------------------------------------------------------------------------

async fn is_bot(state: &AppState, user_id: Uuid) -> Result<bool> {
    let row = sqlx::query("SELECT 1 FROM bots WHERE id = ?")
        .bind(user_id.to_string())
        .fetch_optional(&state.db)
        .await?;
    Ok(row.is_some())
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn valid_description(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= MAX_DESCRIPTION_LEN
}

fn validate(commands: &[CommandDefinition]) -> Result<()> {
    let bad = |why: String| Err(AppError::BadRequest(why));
    if commands.len() > MAX_COMMANDS {
        return bad(format!("at most {MAX_COMMANDS} commands"));
    }
    let mut names = HashSet::new();
    for command in commands {
        if !valid_name(&command.name) || !names.insert(&command.name) {
            return bad(format!(
                "invalid or repeated command name {:?}",
                command.name
            ));
        }
        if !valid_description(&command.description) {
            return bad(format!("invalid description for /{}", command.name));
        }
        if command.options.len() > MAX_OPTIONS {
            return bad(format!("at most {MAX_OPTIONS} options per command"));
        }
        let mut options = HashSet::new();
        for option in &command.options {
            if !valid_name(&option.name) || !options.insert(&option.name) {
                return bad(format!("invalid or repeated option name {:?}", option.name));
            }
            if !valid_description(&option.description) {
                return bad(format!("invalid description for option {}", option.name));
            }
        }
    }
    Ok(())
}

/// Replace the calling bot's commands with the ones given.
async fn register_commands(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<RegisterCommandsRequest>,
) -> Result<Json<Vec<CommandDefinition>>> {
    if !is_bot(&state, user.id).await? {
        return Err(AppError::Denied("only a bot can register commands".into()));
    }
    validate(&body.commands)?;

    let mut tx = state.db.begin().await?;
    sqlx::query("DELETE FROM bot_commands WHERE bot_id = ?")
        .bind(user.id.to_string())
        .execute(&mut *tx)
        .await?;
    for command in &body.commands {
        let options = serde_json::to_string(&command.options)
            .map_err(|e| AppError::BadRequest(e.to_string()))?;
        sqlx::query(
            "INSERT INTO bot_commands (bot_id, name, description, options) VALUES (?, ?, ?, ?)",
        )
        .bind(user.id.to_string())
        .bind(&command.name)
        .bind(&command.description)
        .bind(options)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(body.commands))
}

// ---------------------------------------------------------------------------
// listing and running
// ---------------------------------------------------------------------------

/// Whether `user_id` (a person or a bot) may post in the channel right now:
/// the same rules `send_message` applies.
async fn require_can_post(
    state: &AppState,
    user_id: Uuid,
    server_id: Uuid,
    channel_id: Uuid,
) -> Result<()> {
    permissions::check(
        state,
        user_id,
        Action::ViewChannel,
        server_id,
        Some(channel_id),
    )
    .await?;
    let kind: String =
        sqlx::query_scalar("SELECT kind FROM channels WHERE id = ? AND server_id = ?")
            .bind(channel_id.to_string())
            .bind(server_id.to_string())
            .fetch_one(&state.db)
            .await?;
    let action = match kind.as_str() {
        "announcement" => Action::PostAnnouncement,
        "forum" => {
            return Err(AppError::BadRequest(
                "commands cannot be run in a forum channel".into(),
            ))
        }
        _ => Action::PostMessage,
    };
    permissions::check(state, user_id, action, server_id, Some(channel_id)).await?;
    permissions::require_not_timed_out(state, user_id, server_id).await?;
    crate::verification::check_can_post(state, server_id, user_id).await
}

fn row_to_command(row: &sqlx::sqlite::SqliteRow) -> Result<SlashCommand> {
    let options: String = row.try_get("options")?;
    Ok(SlashCommand {
        bot_id: routes::uuid_of(row, "bot_id")?,
        bot_name: row.try_get("username")?,
        command: CommandDefinition {
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            options: serde_json::from_str(&options)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        },
    })
}

/// The commands the caller can run in this channel: those of bots that are
/// members of the server and may post here.
async fn list_commands(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
) -> Result<Json<Vec<SlashCommand>>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    require_can_post(&state, user.id, server_id, channel_id).await?;

    let rows = sqlx::query(
        "SELECT c.bot_id, c.name, c.description, c.options, u.username
         FROM bot_commands c
         JOIN users u ON u.id = c.bot_id
         JOIN server_members m ON m.user_id = c.bot_id AND m.server_id = ?
         ORDER BY c.name, u.username",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;

    let mut allowed: HashMap<Uuid, bool> = HashMap::new();
    let mut commands = Vec::with_capacity(rows.len());
    for row in &rows {
        let command = row_to_command(row)?;
        let can_post = match allowed.get(&command.bot_id) {
            Some(known) => *known,
            None => {
                let can =
                    match require_can_post(&state, command.bot_id, server_id, channel_id).await {
                        Ok(()) => true,
                        Err(AppError::Forbidden | AppError::Denied(_)) => false,
                        Err(other) => return Err(other),
                    };
                allowed.insert(command.bot_id, can);
                can
            }
        };
        if can_post {
            commands.push(command);
        }
    }
    Ok(Json(commands))
}

fn check_options(command: &CommandDefinition, given: &BTreeMap<String, OptionValue>) -> Result<()> {
    let bad = |why: String| Err(AppError::BadRequest(why));
    if let Some(name) = given
        .keys()
        .find(|name| !command.options.iter().any(|o| &o.name == *name))
    {
        return bad(format!("/{} has no option {name:?}", command.name));
    }
    for option in &command.options {
        let fits = match (given.get(&option.name), option.kind) {
            (None, _) if option.required => {
                return bad(format!("option {} is required", option.name))
            }
            (None, _) => true,
            (Some(OptionValue::String(s)), CommandOptionKind::String) => {
                s.len() <= routes::MAX_MESSAGE_LEN
            }
            (Some(OptionValue::Integer(_)), CommandOptionKind::Integer) => true,
            (Some(OptionValue::Boolean(_)), CommandOptionKind::Boolean) => true,
            (Some(_), _) => false,
        };
        if !fits {
            return bad(format!("invalid value for option {}", option.name));
        }
    }
    Ok(())
}

/// Run a command: deliver it to the bot and wait for its answer, which is
/// returned as the message the bot posted.
async fn invoke_command(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, channel_id)): Path<(String, String)>,
    Json(body): Json<InvokeCommandRequest>,
) -> Result<(StatusCode, Json<Message>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    let channel_id = routes::parse_uuid(&channel_id)?;
    require_can_post(&state, user.id, server_id, channel_id).await?;

    let row = sqlx::query(
        "SELECT c.bot_id, c.name, c.description, c.options, u.username
         FROM bot_commands c
         JOIN users u ON u.id = c.bot_id
         JOIN server_members m ON m.user_id = c.bot_id AND m.server_id = ?
         WHERE c.bot_id = ? AND c.name = ?",
    )
    .bind(server_id.to_string())
    .bind(body.bot_id.to_string())
    .bind(&body.name)
    .fetch_optional(&state.db)
    .await?
    .ok_or(AppError::NotFound)?;
    let command = row_to_command(&row)?;
    require_can_post(&state, command.bot_id, server_id, channel_id)
        .await
        .map_err(|e| match e {
            AppError::Forbidden | AppError::Denied(_) => {
                AppError::Denied(format!("{} cannot post in this channel", command.bot_name))
            }
            other => other,
        })?;
    check_options(&command.command, &body.options)?;

    if !state.hub.is_connected(command.bot_id).await {
        return Err(AppError::BotTimeout(format!(
            "{} did not answer: it is not connected",
            command.bot_name
        )));
    }

    let interaction_id = Uuid::new_v4();
    let (tx, mut rx) = oneshot::channel();
    state.interactions.lock().insert(
        interaction_id,
        Pending {
            bot_id: command.bot_id,
            server_id,
            channel_id,
            answer: tx,
        },
    );
    let _forget = Forget(&state.interactions, interaction_id);

    state
        .hub
        .send_to_user(
            command.bot_id,
            ServerEvent::CommandInvoked {
                server_id,
                channel_id,
                interaction_id,
                command: command.command.name,
                options: body.options,
                user_id: user.id,
                username: user.username,
            },
        )
        .await;

    let timed_out = || AppError::BotTimeout(format!("{} did not answer in time", command.bot_name));
    let answer = match tokio::time::timeout(state.command_timeout, &mut rx).await {
        Ok(answer) => answer,
        // Too late, unless the bot's reply is being posted at this moment.
        Err(_) => {
            if state
                .interactions
                .take(interaction_id, command.bot_id)
                .is_some()
            {
                return Err(timed_out());
            }
            rx.await
        }
    };
    match answer {
        Ok(Ok(message)) => Ok((StatusCode::CREATED, Json(message))),
        Ok(Err(why)) => Err(AppError::Denied(format!(
            "the reply of {} was refused: {why}",
            command.bot_name
        ))),
        Err(_) => Err(timed_out()),
    }
}

/// The bot's answer to a command. It is posted in the channel the command was
/// run in, under the bot's own permissions.
async fn reply(
    State(state): State<AppState>,
    user: AuthUser,
    Path(interaction_id): Path<String>,
    Json(body): Json<InteractionReplyRequest>,
) -> Result<(StatusCode, Json<Message>)> {
    let interaction_id = routes::parse_uuid(&interaction_id)?;
    // Unknown, already answered, expired or someone else's: all the same.
    let pending = state
        .interactions
        .take(interaction_id, user.id)
        .ok_or(AppError::NotFound)?;

    let posted = routes::send_message(
        State(state),
        user,
        Path((
            pending.server_id.to_string(),
            pending.channel_id.to_string(),
        )),
        Json(SendMessageRequest {
            content: body.content,
            reply_to: None,
            attachment_ids: Vec::new(),
        }),
    )
    .await;
    // The user may have gone away; the message is posted either way.
    let _ = pending.answer.send(match &posted {
        Ok((_, Json(message))) => Ok(message.clone()),
        Err(e) => Err(e.to_string()),
    });
    posted
}
