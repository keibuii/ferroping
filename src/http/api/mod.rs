//! REST API, protected by an API key.
//!
//! Each API version is a module (`v1`, later `v2`, …) mounted once under its
//! own prefix, so versions can live side by side.
//!
//! Rust concepts shown here:
//! - `axum::middleware::from_fn_with_state`: a function that runs before
//!   every handler of a router (here, the API key check).
//! - Hashing both secrets before a constant-time compare, so neither timing
//!   nor length leaks; a per-IP limiter locks out repeated failures.

pub mod v1;

use axum::Router;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use std::net::SocketAddr;
use std::time::Instant;

use super::error::ApiError;
use super::rate_limit::{limiter_key, secrets_match};
use crate::app::AppState;

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .nest(v1::PREFIX, v1::routes())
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
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = limiter_key(peer, req.headers(), &state.cfg.trusted_proxies);
    // Before comparing: a locked IP is refused even with the right key.
    state
        .auth_failures
        .check(ip, Instant::now())
        .map_err(ApiError::TooManyAttempts)?;
    // Hash-then-compare: constant time and independent of the key's length.
    let ok = presented_key(req.headers())
        .map(|k| secrets_match(k, expected))
        .unwrap_or(false);
    if !ok {
        tracing::warn!(ip = %ip, "invalid API key");
        state.auth_failures.fail(ip, Instant::now());
        return Err(ApiError::Unauthorized);
    }
    state.auth_failures.succeed(ip);
    Ok(next.run(req).await)
}
