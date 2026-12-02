//! REST API under `/api/v1`, protected by an API key.

pub mod channels;
pub mod checks;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use subtle::ConstantTimeEq;

use super::error::ApiError;
use crate::app::AppState;

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .merge(checks::routes())
        .merge(channels::routes())
        .layer(middleware::from_fn_with_state(state, require_api_key))
}

fn presented_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        return Some(v);
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

async fn require_api_key(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    // Config validation already refuses an empty key; checking again here means
    // an empty key can never match an empty header, whatever built the config.
    let Some(expected) = state.cfg.api_key.as_deref().filter(|k| !k.is_empty()) else {
        return Err(ApiError::ApiDisabled);
    };
    let ok = presented_key(req.headers())
        // Constant-time comparison: no timing hints about how much of the key matched.
        .map(|k| bool::from(k.as_bytes().ct_eq(expected.as_bytes())))
        .unwrap_or(false);
    if !ok {
        return Err(ApiError::Unauthorized);
    }
    Ok(next.run(req).await)
}
