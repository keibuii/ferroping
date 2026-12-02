//! The login page, the login POST (with its brute-force limiter) and logout.
//! The cookie and session machinery lives in `auth.rs`.
//!
//! Rust concepts shown here:
//! - `#[derive(Template)]`: askama compiles `login.html` into Rust at build time.
//! - Extractor order: `Parts` and `PrivateCookieJar` come before the body
//!   `Form`, because the body extractor must be last.
//! - `Option<ConnectInfo<..>>` via `extensions.get`: the peer address is absent
//!   over a Unix socket.

use askama::Template;
use std::net::SocketAddr;
use std::time::Instant;

use axum::Form;
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::PrivateCookieJar;
use serde::Deserialize;

use super::auth::{self, end_session, password_ok, start_session};
use super::{render, render_status};
use crate::app::AppState;
use crate::http::rate_limit::limiter_key;

#[derive(Template)]
#[template(path = "login.html")]
pub(super) struct LoginPage {
    enabled: bool,
    error: Option<String>,
}

pub(super) async fn login_page(State(state): State<AppState>) -> Response {
    render(&LoginPage {
        enabled: state.cfg.admin_password.is_some(),
        error: None,
    })
}

#[derive(Deserialize)]
pub(super) struct LoginForm {
    password: String,
}

pub(super) async fn login(
    State(state): State<AppState>,
    parts: Parts,
    jar: PrivateCookieJar,
    Form(f): Form<LoginForm>,
) -> Response {
    // `ConnectInfo` is absent over a Unix socket, hence the `Option`.
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = limiter_key(peer, &parts.headers, &state.cfg.trusted_proxies);
    // Before comparing: a locked IP is refused even with the right password.
    if let Err(wait) = state.auth_failures.check(ip, Instant::now()) {
        let minutes = wait.as_secs().div_ceil(60).max(1);
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        let mut res = render_status(
            StatusCode::TOO_MANY_REQUESTS,
            &LoginPage {
                enabled: state.cfg.admin_password.is_some(),
                error: Some(format!("Too many attempts, try again in {minutes} {unit}.")),
            },
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, wait.as_secs().max(1).into());
        return res;
    }
    if password_ok(&state.cfg, &f.password) {
        state.auth_failures.succeed(ip);
        (start_session(&state, jar), Redirect::to("/")).into_response()
    } else {
        tracing::warn!(ip = %ip, "failed dashboard login");
        state.auth_failures.fail(ip, Instant::now());
        render_status(
            StatusCode::UNAUTHORIZED,
            &LoginPage {
                enabled: state.cfg.admin_password.is_some(),
                error: Some("Wrong password.".into()),
            },
        )
    }
}

pub(super) async fn logout(State(state): State<AppState>, jar: PrivateCookieJar) -> Response {
    // Revokes every session, not just this one: there is a single admin.
    if let Err(e) = auth::revoke_all_sessions(&state).await {
        tracing::error!(error = %e, "persisting the session epoch failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (end_session(jar), Redirect::to("/login")).into_response()
}
