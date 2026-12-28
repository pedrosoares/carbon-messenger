//! AutoMod message filters (ticket #13).
//!
//! A server owner or a member with [`Permissions::MANAGE_AUTOMOD`] configures
//! automatic filters for the server. Before a message is stored or delivered,
//! the server checks it against the server's rules and blocks a match, telling
//! the author why. Members holding any of a rule's exempt roles are not
//! filtered by that rule.
//!
//! Three kinds of rule are supported:
//!
//! - `blocked_word` — block messages containing a word or phrase
//!   (case-insensitive substring match).
//! - `block_links` — block messages containing links.
//! - `rate_limit` — at most `max_messages` posts per `window_secs` seconds.
//!
//! The rules are enforced on every way to post into a server: the normal
//! message endpoint and incoming webhooks both call [`check_message`].

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, patch},
    Json, Router,
};
use carbonis_protocol::{
    AutoModRule, AutoModRuleKind, CreateAutoModRuleRequest, UpdateAutoModRuleRequest,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    routes,
    state::AppState,
};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/servers/{server_id}/automod",
            get(list_rules).post(create_rule),
        )
        .route(
            "/api/servers/{server_id}/automod/{rule_id}",
            patch(update_rule).delete(delete_rule),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// The longest blocked word or phrase a rule may carry.
const MAX_PATTERN_LEN: usize = 100;
/// The largest `max_messages` a rate-limit rule may set.
const MAX_RATE_LIMIT_MESSAGES: i64 = 1000;
/// The largest rate-limit window, in seconds (one day).
const MAX_RATE_LIMIT_WINDOW_SECS: i64 = 86_400;

/// Whether `content` contains a link. A link is recognised by an `http://` or
/// `https://` scheme, or a `www.` host. The check is case-insensitive.
fn contains_link(content: &str) -> bool {
    let lower = content.to_lowercase();
    lower.contains("http://") || lower.contains("https://") || lower.contains("www.")
}

/// Load the server's rules, oldest first, with their exempt roles.
///
/// When `enabled_only` is set, only the rules that are turned on are returned
/// (the enforcement path); otherwise every rule is returned (the management
/// path).
async fn load_rules(
    state: &AppState,
    server_id: Uuid,
    enabled_only: bool,
) -> Result<Vec<AutoModRule>> {
    let sql = if enabled_only {
        "SELECT id, server_id, kind, pattern, enabled, max_messages, window_secs, created_at
         FROM automod_rules WHERE server_id = ? AND enabled = 1 ORDER BY created_at, rowid"
    } else {
        "SELECT id, server_id, kind, pattern, enabled, max_messages, window_secs, created_at
         FROM automod_rules WHERE server_id = ? ORDER BY created_at, rowid"
    };
    let rows = sqlx::query(sql)
        .bind(server_id.to_string())
        .fetch_all(&state.db)
        .await?;

    let mut rules = Vec::with_capacity(rows.len());
    for row in &rows {
        rules.push(AutoModRule {
            id: routes::uuid_of(row, "id")?,
            server_id,
            kind: match row
                .try_get::<String, _>("kind")
                .map_err(AppError::Internal)?
                .as_str()
            {
                "blocked_word" => AutoModRuleKind::BlockedWord,
                "block_links" => AutoModRuleKind::BlockLinks,
                "rate_limit" => AutoModRuleKind::RateLimit,
                other => {
                    return Err(AppError::Internal(sqlx::Error::Protocol(format!(
                        "unknown automod rule kind {other}"
                    ))))
                }
            },
            pattern: row.try_get("pattern").map_err(AppError::Internal)?,
            enabled: row.try_get("enabled").map_err(AppError::Internal)?,
            max_messages: row.try_get("max_messages").map_err(AppError::Internal)?,
            window_secs: row.try_get("window_secs").map_err(AppError::Internal)?,
            exempt_role_ids: Vec::new(),
            created_at: row.try_get("created_at").map_err(AppError::Internal)?,
        });
    }

    // Attach the exempt roles in one query, grouped by rule.
    if !rules.is_empty() {
        let rows = sqlx::query(
            "SELECT aer.rule_id, aer.role_id
             FROM automod_exempt_roles aer
             JOIN automod_rules ar ON ar.id = aer.rule_id
             WHERE ar.server_id = ?",
        )
        .bind(server_id.to_string())
        .fetch_all(&state.db)
        .await?;
        for row in &rows {
            let rule_id = routes::uuid_of(row, "rule_id")?;
            let role_id = routes::uuid_of(row, "role_id")?;
            if let Some(rule) = rules.iter_mut().find(|r| r.id == rule_id) {
                rule.exempt_role_ids.push(role_id);
            }
        }
    }

    Ok(rules)
}

/// Validate the kind-specific fields of a create request.
fn validate_create(body: &CreateAutoModRuleRequest) -> Result<()> {
    match body.kind {
        AutoModRuleKind::BlockedWord => {
            let pattern = body
                .pattern
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    AppError::BadRequest("a blocked word rule needs a pattern".into())
                })?;
            if pattern.chars().count() > MAX_PATTERN_LEN {
                return Err(AppError::BadRequest(format!(
                    "pattern must be at most {MAX_PATTERN_LEN} characters"
                )));
            }
        }
        AutoModRuleKind::BlockLinks => {}
        AutoModRuleKind::RateLimit => {
            let max = body.max_messages.ok_or_else(|| {
                AppError::BadRequest("a rate-limit rule needs max_messages".into())
            })?;
            let window = body.window_secs.ok_or_else(|| {
                AppError::BadRequest("a rate-limit rule needs window_secs".into())
            })?;
            if !(1..=MAX_RATE_LIMIT_MESSAGES).contains(&max) {
                return Err(AppError::BadRequest(format!(
                    "max_messages must be between 1 and {MAX_RATE_LIMIT_MESSAGES}"
                )));
            }
            if !(1..=MAX_RATE_LIMIT_WINDOW_SECS).contains(&window) {
                return Err(AppError::BadRequest(format!(
                    "window_secs must be between 1 and {MAX_RATE_LIMIT_WINDOW_SECS}"
                )));
            }
        }
    }
    Ok(())
}

/// Check that every role in `role_ids` is a role of `server_id`.
async fn require_roles_of_server(
    state: &AppState,
    server_id: Uuid,
    role_ids: &[Uuid],
) -> Result<()> {
    for role_id in role_ids {
        let found: Option<i64> = sqlx::query("SELECT 1 FROM roles WHERE id = ? AND server_id = ?")
            .bind(role_id.to_string())
            .bind(server_id.to_string())
            .fetch_optional(&state.db)
            .await?
            .map(|_| 1);
        if found.is_none() {
            return Err(AppError::BadRequest(
                "exempt role is not a role of this server".into(),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// management endpoints (authenticated, permission-checked)
// ---------------------------------------------------------------------------

/// The server's AutoMod rules, oldest first.
async fn list_rules(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
) -> Result<Json<Vec<AutoModRule>>> {
    let server_id = routes::parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ManageAutoMod, server_id, None).await?;
    let rules = load_rules(&state, server_id, false).await?;
    Ok(Json(rules))
}

/// Create an AutoMod rule. It is turned on immediately.
async fn create_rule(
    State(state): State<AppState>,
    user: AuthUser,
    Path(server_id): Path<String>,
    Json(body): Json<CreateAutoModRuleRequest>,
) -> Result<(StatusCode, Json<AutoModRule>)> {
    let server_id = routes::parse_uuid(&server_id)?;
    permissions::check(&state, user.id, Action::ManageAutoMod, server_id, None).await?;
    validate_create(&body)?;
    require_roles_of_server(&state, server_id, &body.exempt_role_ids).await?;

    let id = Uuid::new_v4();
    let now = now_ms();
    let pattern = match body.kind {
        AutoModRuleKind::BlockedWord => body.pattern.as_deref().map(str::trim).map(str::to_string),
        _ => None,
    };
    let (max_messages, window_secs) = match body.kind {
        AutoModRuleKind::RateLimit => (body.max_messages, body.window_secs),
        _ => (None, None),
    };

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "INSERT INTO automod_rules (id, server_id, kind, pattern, enabled, max_messages, window_secs, created_at)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(server_id.to_string())
    .bind(kind_str(body.kind))
    .bind(&pattern)
    .bind(max_messages)
    .bind(window_secs)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    for role_id in &body.exempt_role_ids {
        sqlx::query("INSERT INTO automod_exempt_roles (rule_id, role_id) VALUES (?, ?)")
            .bind(id.to_string())
            .bind(role_id.to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(AutoModRule {
            id,
            server_id,
            kind: body.kind,
            pattern,
            enabled: true,
            max_messages,
            window_secs,
            exempt_role_ids: body.exempt_role_ids,
            created_at: now,
        }),
    ))
}

fn kind_str(kind: AutoModRuleKind) -> &'static str {
    match kind {
        AutoModRuleKind::BlockedWord => "blocked_word",
        AutoModRuleKind::BlockLinks => "block_links",
        AutoModRuleKind::RateLimit => "rate_limit",
    }
}

/// Edit an AutoMod rule: its pattern, whether it is on, its rate-limit values
/// or its exempt roles. Only the fields present are changed.
async fn update_rule(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, rule_id)): Path<(String, String)>,
    Json(body): Json<UpdateAutoModRuleRequest>,
) -> Result<Json<AutoModRule>> {
    let server_id = routes::parse_uuid(&server_id)?;
    let rule_id = routes::parse_uuid(&rule_id)?;
    permissions::check(&state, user.id, Action::ManageAutoMod, server_id, None).await?;

    let existing = load_rule(&state, server_id, rule_id)
        .await?
        .ok_or(AppError::NotFound)?;

    // Merge the requested changes onto the existing rule.
    let mut pattern = existing.pattern.clone();
    let mut enabled = existing.enabled;
    let mut max_messages = existing.max_messages;
    let mut window_secs = existing.window_secs;
    let mut exempt_role_ids = existing.exempt_role_ids.clone();

    if let Some(p) = body.pattern.as_deref().map(str::trim) {
        if p.is_empty() {
            return Err(AppError::BadRequest("pattern must not be empty".into()));
        }
        if p.chars().count() > MAX_PATTERN_LEN {
            return Err(AppError::BadRequest(format!(
                "pattern must be at most {MAX_PATTERN_LEN} characters"
            )));
        }
        pattern = Some(p.to_string());
    }
    if let Some(e) = body.enabled {
        enabled = e;
    }
    if let Some(m) = body.max_messages {
        if !(1..=MAX_RATE_LIMIT_MESSAGES).contains(&m) {
            return Err(AppError::BadRequest(format!(
                "max_messages must be between 1 and {MAX_RATE_LIMIT_MESSAGES}"
            )));
        }
        max_messages = Some(m);
    }
    if let Some(w) = body.window_secs {
        if !(1..=MAX_RATE_LIMIT_WINDOW_SECS).contains(&w) {
            return Err(AppError::BadRequest(format!(
                "window_secs must be between 1 and {MAX_RATE_LIMIT_WINDOW_SECS}"
            )));
        }
        window_secs = Some(w);
    }
    if let Some(roles) = body.exempt_role_ids {
        require_roles_of_server(&state, server_id, &roles).await?;
        exempt_role_ids = roles;
    }

    // A rate-limit rule must keep both of its values; a blocked-word rule must
    // keep a pattern.
    if existing.kind == AutoModRuleKind::RateLimit
        && (max_messages.is_none() || window_secs.is_none())
    {
        return Err(AppError::BadRequest(
            "a rate-limit rule needs both max_messages and window_secs".into(),
        ));
    }
    if existing.kind == AutoModRuleKind::BlockedWord && pattern.is_none() {
        return Err(AppError::BadRequest(
            "a blocked-word rule needs a pattern".into(),
        ));
    }

    let mut tx = state.db.begin().await?;
    sqlx::query(
        "UPDATE automod_rules SET pattern = ?, enabled = ?, max_messages = ?, window_secs = ? WHERE id = ? AND server_id = ?",
    )
    .bind(&pattern)
    .bind(enabled)
    .bind(max_messages)
    .bind(window_secs)
    .bind(rule_id.to_string())
    .bind(server_id.to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM automod_exempt_roles WHERE rule_id = ?")
        .bind(rule_id.to_string())
        .execute(&mut *tx)
        .await?;
    for role_id in &exempt_role_ids {
        sqlx::query("INSERT INTO automod_exempt_roles (rule_id, role_id) VALUES (?, ?)")
            .bind(rule_id.to_string())
            .bind(role_id.to_string())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    Ok(Json(AutoModRule {
        id: rule_id,
        server_id,
        kind: existing.kind,
        pattern,
        enabled,
        max_messages,
        window_secs,
        exempt_role_ids,
        created_at: existing.created_at,
    }))
}

/// Delete an AutoMod rule.
async fn delete_rule(
    State(state): State<AppState>,
    user: AuthUser,
    Path((server_id, rule_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let server_id = routes::parse_uuid(&server_id)?;
    let rule_id = routes::parse_uuid(&rule_id)?;
    permissions::check(&state, user.id, Action::ManageAutoMod, server_id, None).await?;

    let result = sqlx::query("DELETE FROM automod_rules WHERE id = ? AND server_id = ?")
        .bind(rule_id.to_string())
        .bind(server_id.to_string())
        .execute(&state.db)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Load a single rule of the server, with its exempt roles.
async fn load_rule(
    state: &AppState,
    server_id: Uuid,
    rule_id: Uuid,
) -> Result<Option<AutoModRule>> {
    let rules = load_rules(state, server_id, false).await?;
    Ok(rules.into_iter().find(|r| r.id == rule_id))
}

// ---------------------------------------------------------------------------
// enforcement
// ---------------------------------------------------------------------------

/// Check a message about to be posted against the server's AutoMod rules.
///
/// Returns `Ok(())` when the message may be posted, or `Err(Denied(reason))`
/// when a rule blocks it, with a reason that tells the author why. The message
/// is **not** stored or delivered when this returns an error: callers must run
/// this before inserting the message.
///
/// A member holding any of a rule's exempt roles is not filtered by that rule.
pub async fn check_message(
    state: &AppState,
    server_id: Uuid,
    author_id: Uuid,
    content: &str,
) -> Result<()> {
    let rules = load_rules(state, server_id, true).await?;
    if rules.is_empty() {
        return Ok(());
    }

    // The roles that apply to the author, computed once for every rule.
    let author_roles = permissions::applicable_role_ids(state, server_id, author_id).await;
    let now = now_ms();

    for rule in &rules {
        // Exempt roles skip this rule entirely.
        if !rule.exempt_role_ids.is_empty()
            && rule
                .exempt_role_ids
                .iter()
                .any(|r| author_roles.contains(r))
        {
            continue;
        }

        match rule.kind {
            AutoModRuleKind::BlockedWord => {
                if let Some(pattern) = rule.pattern.as_deref() {
                    let haystack = content.to_lowercase();
                    let needle = pattern.to_lowercase();
                    if haystack.contains(&needle) {
                        return Err(AppError::Denied(
                            "your message was blocked by a server filter: it contains a blocked word or phrase".into(),
                        ));
                    }
                }
            }
            AutoModRuleKind::BlockLinks => {
                if contains_link(content) {
                    return Err(AppError::Denied(
                        "your message was blocked by a server filter: links are not allowed".into(),
                    ));
                }
            }
            AutoModRuleKind::RateLimit => {
                if let (Some(max), Some(window)) = (rule.max_messages, rule.window_secs) {
                    let window_start = now - window.saturating_mul(1000);
                    let count: i64 = sqlx::query(
                        "SELECT COUNT(*) AS c FROM messages m
                             JOIN channels c ON c.id = m.channel_id
                             WHERE c.server_id = ? AND m.author_id = ? AND m.created_at >= ?",
                    )
                    .bind(server_id.to_string())
                    .bind(author_id.to_string())
                    .bind(window_start)
                    .fetch_one(&state.db)
                    .await?
                    .try_get("c")
                    .map_err(AppError::Internal)?;
                    if count >= max {
                        return Err(AppError::Denied(
                            "you are posting too quickly: please wait before posting again".into(),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}
