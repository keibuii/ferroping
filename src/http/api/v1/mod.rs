//! Version 1 of the REST API: the routes and JSON shapes served under
//! `/api/v1`. The operations behind them live in `crate::service`.
//!
//! Everything a v1 client can see lives in this module. A breaking change
//! (a removed or renamed field, a changed meaning) goes into a new `v2`
//! module mounted beside this one, so v1 clients keep working; see
//! "API versioning" in the README.
//!
//! Rust concepts shown here:
//! - Nested modules mirror the URL: `api::v1::checks` serves `/api/v1/checks`.
//! - `Router::nest` mounts a whole router under a prefix, so the routes in
//!   `checks` and `channels` are written without it.

pub mod channels;
pub mod checks;

use axum::Router;

use crate::app::AppState;

/// The URL prefix of this version.
pub const PREFIX: &str = "/api/v1";

/// Every v1 route, relative to [`PREFIX`].
pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(checks::routes())
        .merge(channels::routes())
}
