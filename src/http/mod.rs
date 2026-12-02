//! HTTP layer: routes and handlers.

pub mod client_ip;
pub mod ping;

use axum::Router;

use crate::app::AppState;

/// All routes of the application.
pub fn router(state: AppState) -> Router {
    Router::new().merge(ping::routes()).with_state(state)
}
