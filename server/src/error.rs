//! The single error type every handler returns, and how it maps to HTTP.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use carbonis_protocol::ErrorBody;

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("unauthenticated")]
    Unauthenticated,
    #[error("forbidden")]
    Forbidden,
    /// Forbidden, with a reason the caller can act on. Still a 403.
    #[error("forbidden: {0}")]
    Denied(String),
    #[error("{0}")]
    BadRequest(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("not found")]
    NotFound,
    #[error("rate limit exceeded")]
    TooManyRequests,
    /// The uploaded file is larger than the server's configured limit.
    #[error("file too large: {0}")]
    PayloadTooLarge(String),
    /// A bot did not answer a slash command.
    #[error("{0}")]
    BotTimeout(String),
    /// The voice media backend is not configured or refused the configured
    /// credentials. Maps to 503 with a message the operator can act on.
    #[error("{0}")]
    MediaUnavailable(String),
    /// The voice media backend could not complete the request. Maps to 502.
    #[error("{0}")]
    MediaFailed(String),
    #[error("internal error")]
    Internal(#[from] sqlx::Error),
}

impl AppError {
    fn status(&self) -> StatusCode {
        match self {
            AppError::Unauthenticated => StatusCode::UNAUTHORIZED,
            AppError::Forbidden => StatusCode::FORBIDDEN,
            AppError::Denied(_) => StatusCode::FORBIDDEN,
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::Conflict(_) => StatusCode::CONFLICT,
            AppError::NotFound => StatusCode::NOT_FOUND,
            AppError::TooManyRequests => StatusCode::TOO_MANY_REQUESTS,
            AppError::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::BotTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            AppError::MediaUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            AppError::MediaFailed(_) => StatusCode::BAD_GATEWAY,
            AppError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // Log internals, never leak them to the client.
        if let AppError::Internal(e) = &self {
            tracing::warn!(error = %e, "internal error");
        }
        (
            self.status(),
            Json(ErrorBody {
                error: self.to_string(),
            }),
        )
            .into_response()
    }
}

pub type Result<T> = std::result::Result<T, AppError>;
