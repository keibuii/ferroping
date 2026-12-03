//! The service layer: the operations that change checks and channels, shared
//! by every front end (the REST API in `http::api::v1` and the HTML dashboard
//! in `http::dashboard`).
//!
//! A service function takes `&AppState` and plain input structs, keeps the
//! database and the in-memory `Registry`/scheduler in step, and returns a
//! [`ServiceError`] that says *what* went wrong, not *how to show it*. Each
//! front end turns that error into its own response: JSON for the API
//! (`ApiError`), an HTML page for the dashboard (`DashboardError`). So this
//! module knows nothing about HTTP, serde shapes or templates.
//!
//! Rust concepts shown here:
//! - An error enum derived with `thiserror`: `#[error("…")]` writes the
//!   `Display` impl, and `#[from]` writes a `From` impl so `?` converts.
//! - Hand-written `From` conversions between layers (`DbError`,
//!   `ScheduleError`, `NotifyError` → `ServiceError`), used where one source
//!   error must map to different variants.

pub mod channels;
pub mod checks;

use crate::db::DbError;
use crate::domain::schedule::ScheduleError;
use crate::notify::NotifyError;

/// Why a service call failed. Front ends map each variant to a status code.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// The check or channel does not exist.
    #[error("not found")]
    NotFound,
    /// The input is wrong; the message says how, and is safe to show.
    #[error("{0}")]
    Invalid(String),
    /// The input clashes with existing data (e.g. a ping key already taken).
    #[error("{0}")]
    Conflict(String),
    /// The write queue is full (the database is slow or failing); retry later.
    #[error("busy: the write queue is full, retry later")]
    Busy,
    /// A notification endpoint refused our test message. The message never
    /// carries the endpoint's response body (see `NotifyError::Status`).
    #[error("{0}")]
    Upstream(String),
    /// A bug or an infrastructure failure. Its text is for the log only: it
    /// can name files, SQL or addresses, so front ends show a generic message.
    #[error("internal error")]
    Internal(#[from] anyhow::Error),
}

/// Storage failures are internal. There is deliberately no blanket
/// `From<sqlx::Error>`: a `UNIQUE` violation that means "already taken" is
/// mapped to `Conflict` explicitly where the insert happens.
impl From<DbError> for ServiceError {
    fn from(e: DbError) -> Self {
        ServiceError::Internal(e.into())
    }
}

/// A schedule the user typed that is out of range or does not parse.
impl From<ScheduleError> for ServiceError {
    fn from(e: ScheduleError) -> Self {
        ServiceError::Invalid(e.to_string())
    }
}

impl From<NotifyError> for ServiceError {
    fn from(e: NotifyError) -> Self {
        match e {
            NotifyError::InvalidConfig(m) => ServiceError::Invalid(m),
            // The user can fix this one (other URL, or allow private targets).
            NotifyError::Blocked(m) => ServiceError::Invalid(m),
            other => ServiceError::Upstream(other.to_string()),
        }
    }
}
