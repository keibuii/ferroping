//! The JSON error type returned by the REST API.
//!
//! Rust concepts shown here: implementing axum's `IntoResponse` for our own
//! type, so handlers can simply return `Result<T, ApiError>` and use `?`.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::http::header::RETRY_AFTER;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::db::DbError;
use crate::notify::NotifyError;
use crate::schedule::ScheduleError;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    InvalidInput(String),
    #[error("missing or invalid API key")]
    Unauthorized,
    #[error("API disabled: set FERROPING_API_KEY to enable it")]
    ApiDisabled,
    #[error("{0}")]
    Conflict(String),
    /// A notification endpoint refused our test message.
    #[error("{0}")]
    Upstream(String),
    /// The write queue is full (the database is slow or failing); retry later.
    #[error("busy: the write queue is full, retry later")]
    Busy,
    /// Too many wrong secrets from this IP; carries how long to wait.
    #[error("too many failed attempts, retry later")]
    TooManyAttempts(std::time::Duration),
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

impl ApiError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            ApiError::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            ApiError::InvalidInput(_) => (StatusCode::BAD_REQUEST, "invalid_input"),
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            ApiError::ApiDisabled => (StatusCode::UNAUTHORIZED, "api_disabled"),
            ApiError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            ApiError::Upstream(_) => (StatusCode::BAD_GATEWAY, "notify_failed"),
            ApiError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            ApiError::TooManyAttempts(_) => (StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"),
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let ApiError::Internal(e) = &self {
            tracing::error!(error = %format!("{e:#}"), "internal error");
        }
        let (status, code) = self.status_and_code();
        let retry_after = match &self {
            ApiError::TooManyAttempts(d) => Some(d.as_secs().max(1)),
            _ => None,
        };
        let mut res = (
            status,
            Json(json!({ "error": self.to_string(), "code": code })),
        )
            .into_response();
        if let Some(secs) = retry_after {
            res.headers_mut().insert(RETRY_AFTER, secs.into());
        }
        res
    }
}

impl From<DbError> for ApiError {
    fn from(e: DbError) -> Self {
        ApiError::Internal(e.into())
    }
}

impl From<ScheduleError> for ApiError {
    fn from(e: ScheduleError) -> Self {
        ApiError::InvalidInput(e.to_string())
    }
}

impl From<NotifyError> for ApiError {
    fn from(e: NotifyError) -> Self {
        match e {
            NotifyError::InvalidConfig(m) => ApiError::InvalidInput(m),
            // The user can fix this one (other URL, or allow private targets).
            NotifyError::Blocked(m) => ApiError::InvalidInput(m),
            other => ApiError::Upstream(other.to_string()),
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(e: JsonRejection) -> Self {
        ApiError::InvalidInput(e.body_text())
    }
}
