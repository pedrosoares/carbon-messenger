//! Member onboarding (ticket #32).
//!
//! The server owner sets up questions whose options each grant a role. A new
//! member answers them on joining and receives the chosen roles; channels
//! unlocked by those roles appear immediately through the usual
//! [`MemberRolesUpdated`](carbonis_protocol::ServerEvent::MemberRolesUpdated)
//! fan-out.
//!
//! Only roles without management or moderation permissions may be granted:
//! see [`crate::permissions::is_privileged`]. The rule is checked both when
//! the owner creates a question and again when a member completes it, so a
//! role that later gains power can never be handed out through onboarding.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use carbonis_protocol::{
    CompleteOnboardingRequest, CreateOnboardingQuestionRequest, OnboardingOption,
    OnboardingQuestion, OnboardingStatus,
};
use sqlx::Row;
use uuid::Uuid;

use crate::{
    auth::{now_ms, AuthUser},
    error::{AppError, Result},
    permissions::{self, Action},
    state::AppState,
};

const MAX_PROMPT_LEN: usize = 200;
const MAX_LABEL_LEN: usize = 100;
const MAX_OPTIONS: usize = 25;

/// The onboarding of a server as the calling member sees it: the questions
/// and whether the member has already been through them.
pub async fn get_onboarding(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
) -> Result<Json<OnboardingStatus>> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let questions = questions_of(&state, server_id).await?;
    let completed: Option<(i64,)> = sqlx::query_as(
        "SELECT completed_at FROM onboarding_completions WHERE server_id = ? AND user_id = ?",
    )
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .fetch_optional(&state.db)
    .await?;

    Ok(Json(OnboardingStatus {
        completed: completed.is_some(),
        questions,
    }))
}

/// Create an onboarding question. Only members with [`Action::ManageRoles`]
/// may do so, and every option's role must be a plain role of this server
/// without management or moderation permissions.
pub async fn create_question(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<CreateOnboardingQuestionRequest>,
) -> Result<(StatusCode, Json<OnboardingQuestion>)> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ManageRoles, server_id, None).await?;

    let prompt = body.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT_LEN {
        return Err(AppError::BadRequest(format!(
            "prompt must be 1-{} characters",
            MAX_PROMPT_LEN
        )));
    }
    if body.options.is_empty() || body.options.len() > MAX_OPTIONS {
        return Err(AppError::BadRequest(format!(
            "a question needs 1-{} options",
            MAX_OPTIONS
        )));
    }

    let mut question = OnboardingQuestion {
        id: Uuid::new_v4(),
        server_id,
        prompt: prompt.to_string(),
        options: Vec::with_capacity(body.options.len()),
    };
    let now = now_ms();
    let position: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM onboarding_questions WHERE server_id = ?")
            .bind(server_id.to_string())
            .fetch_one(&state.db)
            .await?;

    let mut tx = state.db.begin().await?;
    for option in &body.options {
        let label = option.label.trim();
        if label.is_empty() || label.chars().count() > MAX_LABEL_LEN {
            return Err(AppError::BadRequest(format!(
                "option label must be 1-{} characters",
                MAX_LABEL_LEN
            )));
        }
        ensure_grantable_role(&mut tx, server_id, option.role_id).await?;
        question.options.push(OnboardingOption {
            id: Uuid::new_v4(),
            label: label.to_string(),
            role_id: option.role_id,
        });
    }

    sqlx::query(
        "INSERT INTO onboarding_questions (id, server_id, prompt, position, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(question.id.to_string())
    .bind(server_id.to_string())
    .bind(&question.prompt)
    .bind(position)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    for option in &question.options {
        sqlx::query(
            "INSERT INTO onboarding_options (id, question_id, label, role_id) VALUES (?, ?, ?, ?)",
        )
        .bind(option.id.to_string())
        .bind(question.id.to_string())
        .bind(&option.label)
        .bind(option.role_id.to_string())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    broadcast_updated(&state, server_id).await;
    Ok((StatusCode::CREATED, Json(question)))
}

/// Delete an onboarding question. Only members with [`Action::ManageRoles`]
/// may do so.
pub async fn delete_question(
    State(state): State<AppState>,
    user: AuthUser,
    Path((id, question_id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    let question_id = parse_uuid(&question_id)?;
    permissions::check(&state, user.id, Action::ManageRoles, server_id, None).await?;

    let removed = sqlx::query("DELETE FROM onboarding_questions WHERE id = ? AND server_id = ?")
        .bind(question_id.to_string())
        .bind(server_id.to_string())
        .execute(&state.db)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(AppError::NotFound);
    }

    broadcast_updated(&state, server_id).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Complete the onboarding: validate the answers, grant the chosen roles and
/// record the completion. The roles are broadcast right away, so channels
/// unlocked by them appear immediately.
pub async fn complete_onboarding(
    State(state): State<AppState>,
    user: AuthUser,
    Path(id): Path<String>,
    Json(body): Json<CompleteOnboardingRequest>,
) -> Result<StatusCode> {
    let server_id = parse_uuid(&id)?;
    permissions::check(&state, user.id, Action::ViewServer, server_id, None).await?;

    let already: Option<(i64,)> = sqlx::query_as(
        "SELECT completed_at FROM onboarding_completions WHERE server_id = ? AND user_id = ?",
    )
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .fetch_optional(&state.db)
    .await?;
    if already.is_some() {
        return Err(AppError::BadRequest("onboarding already completed".into()));
    }

    let questions = questions_of(&state, server_id).await?;
    if questions.is_empty() {
        return Err(AppError::BadRequest("no onboarding questions".into()));
    }
    // Every question must be answered exactly once, with one of its options.
    if body.answers.len() != questions.len() {
        return Err(AppError::BadRequest(
            "every question must be answered".into(),
        ));
    }
    let mut tx = state.db.begin().await?;
    for answer in &body.answers {
        let Some(question) = questions.iter().find(|q| q.id == answer.question_id) else {
            return Err(AppError::BadRequest("unknown question".into()));
        };
        let Some(option) = question.options.iter().find(|o| o.id == answer.option_id) else {
            return Err(AppError::BadRequest("unknown option".into()));
        };
        // Re-check the role: it may have gained management or moderation
        // permissions since the question was created.
        ensure_grantable_role(&mut tx, server_id, option.role_id).await?;
        sqlx::query(
            "INSERT OR IGNORE INTO member_roles (server_id, user_id, role_id) VALUES (?, ?, ?)",
        )
        .bind(server_id.to_string())
        .bind(user.id.to_string())
        .bind(option.role_id.to_string())
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT OR IGNORE INTO onboarding_completions (server_id, user_id, completed_at)
         VALUES (?, ?, ?)",
    )
    .bind(server_id.to_string())
    .bind(user.id.to_string())
    .bind(now_ms())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Push the new roles to every member so the member list and the channel
    // visibility of everyone update immediately. The event carries the
    // member's full role set, like the role-management endpoint does.
    let role_ids: Vec<String> =
        sqlx::query_scalar("SELECT role_id FROM member_roles WHERE server_id = ? AND user_id = ?")
            .bind(server_id.to_string())
            .bind(user.id.to_string())
            .fetch_all(&state.db)
            .await?;
    let role_ids: Vec<Uuid> = role_ids
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    let event = carbonis_protocol::ServerEvent::MemberRolesUpdated {
        server_id,
        user_id: user.id,
        role_ids,
    };
    let member_ids = permissions::member_ids(&state, server_id).await;
    state
        .hub
        .send_to_server(server_id, &member_ids, event)
        .await;

    Ok(StatusCode::NO_CONTENT)
}

/// The onboarding questions of a server with their options, in order.
async fn questions_of(state: &AppState, server_id: Uuid) -> Result<Vec<OnboardingQuestion>> {
    let rows = sqlx::query(
        "SELECT id, server_id, prompt FROM onboarding_questions
         WHERE server_id = ? ORDER BY position, created_at",
    )
    .bind(server_id.to_string())
    .fetch_all(&state.db)
    .await?;

    let mut questions = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id").map_err(AppError::Internal)?;
        let server_id: String = row.try_get("server_id").map_err(AppError::Internal)?;
        let options = sqlx::query(
            "SELECT id, label, role_id FROM onboarding_options WHERE question_id = ? ORDER BY rowid",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await?;
        questions.push(OnboardingQuestion {
            id: Uuid::parse_str(&id)
                .map_err(|e| AppError::Internal(sqlx::Error::Decode(Box::new(e))))?,
            server_id: Uuid::parse_str(&server_id)
                .map_err(|e| AppError::Internal(sqlx::Error::Decode(Box::new(e))))?,
            prompt: row.try_get("prompt").map_err(AppError::Internal)?,
            options: options
                .iter()
                .filter_map(|option| {
                    Some(OnboardingOption {
                        id: Uuid::parse_str(&option.try_get::<String, _>("id").ok()?).ok()?,
                        label: option.try_get("label").ok()?,
                        role_id: Uuid::parse_str(&option.try_get::<String, _>("role_id").ok()?)
                            .ok()?,
                    })
                })
                .collect(),
        });
    }
    Ok(questions)
}

/// Refuse a role that onboarding may not grant: it must belong to this
/// server, must not be the managed `@everyone` role, and must carry no
/// management or moderation permissions.
async fn ensure_grantable_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    server_id: Uuid,
    role_id: Uuid,
) -> Result<()> {
    let role = sqlx::query("SELECT permissions, managed FROM roles WHERE id = ? AND server_id = ?")
        .bind(role_id.to_string())
        .bind(server_id.to_string())
        .fetch_optional(&mut **tx)
        .await?;
    let Some(role) = role else {
        return Err(AppError::BadRequest("role is not on this server".into()));
    };
    let managed: bool = role.try_get("managed").unwrap_or(true);
    if managed {
        return Err(AppError::BadRequest(
            "the @everyone role cannot be granted by onboarding".into(),
        ));
    }
    let permissions: i64 = role.try_get("permissions").unwrap_or(0);
    if permissions::is_privileged(carbonis_protocol::Permissions(permissions as u64)) {
        return Err(AppError::BadRequest(
            "roles with management or moderation permissions cannot be granted by onboarding"
                .into(),
        ));
    }
    Ok(())
}

/// Tell every member of the server that the onboarding questions changed.
async fn broadcast_updated(state: &AppState, server_id: Uuid) {
    let member_ids = permissions::member_ids(state, server_id).await;
    state
        .hub
        .send_to_server(
            server_id,
            &member_ids,
            carbonis_protocol::ServerEvent::OnboardingUpdated { server_id },
        )
        .await;
}

fn parse_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| AppError::BadRequest("invalid id".into()))
}
