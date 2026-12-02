//! HTTP layer: routes and handlers.

pub mod api;
pub mod client_ip;
pub mod dashboard;
pub mod error;
pub mod ping;

use axum::Router;

use crate::app::AppState;

/// All routes of the application.
pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(ping::routes())
        .merge(api::routes(state.clone()))
        .merge(dashboard::routes())
        .with_state(state)
}
