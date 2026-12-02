//! The HTTP layer's error types: `ApiError`, returned as JSON by the REST API,
//! and `DashboardError`, rendered as an HTML page by the dashboard. Both are
//! built from the service layer's `ServiceError`; each picks its own format.
//!
//! Rust concepts shown here:
//! - Implementing axum's `IntoResponse` for our own types, so handlers can
//!   simply return `Result<T, ApiError>` (or `DashboardError`) and use `?`.
//! - `From` conversions between layers: `?` on a `ServiceError` inside a
//!   handler becomes the front end's error without any `map_err`.
//! - A newtype (`DashboardError(ServiceError)`): a type of our own around
//!   another one, so it can have a different `IntoResponse`.

use askama::Template;
use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::http::header::RETRY_AFTER;
use axum::response::{Html, IntoResponse, Response};
use serde_json::json;

use crate::db::DbError;
use crate::service::ServiceError;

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

impl From<ServiceError> for ApiError {
    fn from(e: ServiceError) -> Self {
        match e {
            ServiceError::NotFound => ApiError::NotFound,
            ServiceError::Invalid(m) => ApiError::InvalidInput(m),
            ServiceError::Conflict(m) => ApiError::Conflict(m),
            ServiceError::Busy => ApiError::Busy,
            ServiceError::Upstream(m) => ApiError::Upstream(m),
            ServiceError::Internal(e) => ApiError::Internal(e),
        }
    }
}

impl From<JsonRejection> for ApiError {
    fn from(e: JsonRejection) -> Self {
        ApiError::InvalidInput(e.body_text())
    }
}

/// An error on a dashboard page, shown as HTML (`templates/error.html`) with
/// the matching status code instead of the API's JSON.
#[derive(Debug)]
pub struct DashboardError(pub ServiceError);

impl From<ServiceError> for DashboardError {
    fn from(e: ServiceError) -> Self {
        DashboardError(e)
    }
}

/// Dashboard handlers also read the database directly (lists, history).
impl From<DbError> for DashboardError {
    fn from(e: DbError) -> Self {
        DashboardError(e.into())
    }
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    title: String,
    message: String,
}

impl IntoResponse for DashboardError {
    fn into_response(self) -> Response {
        let status = match &self.0 {
            ServiceError::NotFound => StatusCode::NOT_FOUND,
            ServiceError::Invalid(_) => StatusCode::BAD_REQUEST,
            ServiceError::Conflict(_) => StatusCode::CONFLICT,
            ServiceError::Busy => StatusCode::SERVICE_UNAVAILABLE,
            ServiceError::Upstream(_) => StatusCode::BAD_GATEWAY,
            ServiceError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = match self.0 {
            // The detail can name files, SQL or addresses: log it, and show
            // the browser only a generic message.
            ServiceError::Internal(e) => {
                tracing::error!(error = %format!("{e:#}"), "internal error");
                "Something went wrong on the server. The details are in its log.".to_string()
            }
            other => other.to_string(),
        };
        let page = ErrorPage {
            title: status.canonical_reason().unwrap_or("Error").to_string(),
            message,
        };
        match page.render() {
            Ok(html) => (status, Html(html)).into_response(),
            Err(e) => {
                tracing::error!(error = %e, "template error");
                status.into_response()
            }
        }
    }
}
