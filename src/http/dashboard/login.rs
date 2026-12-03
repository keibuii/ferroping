//! The login page, the login POST (with its brute-force limiter) and logout.
//! The cookie and session machinery lives in `auth.rs`.
//!
//! Rust concepts shown here:
//! - `#[derive(Template)]`: askama compiles `login.html` into Rust at build time.
//! - Extractor order: `PrivateCookieJar` comes before the whole `Request`,
//!   because the extractor that takes the body must be last.
//! - Running an extractor by hand (`Form::from_request`) on a request rebuilt
//!   from its parts and a body we already read.
//! - `Option<ConnectInfo<..>>` via `extensions.get`: the peer address is absent
//!   over a Unix socket.

use askama::Template;
use std::net::SocketAddr;
use std::time::Instant;

use axum::Form;
use axum::extract::{ConnectInfo, FromRequest, Request, State};
use axum::http::StatusCode;
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::PrivateCookieJar;
use serde::Deserialize;

use super::auth::{self, Session, end_session, password_ok, start_session};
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

/// Largest login form accepted. A password field needs far less.
const LOGIN_BODY_LIMIT: usize = 16 * 1024;

pub(super) async fn login(
    State(state): State<AppState>,
    jar: PrivateCookieJar,
    req: Request,
) -> Response {
    // `ConnectInfo` is absent over a Unix socket, hence the `Option`.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = limiter_key(peer, req.headers(), &state.cfg.trusted_proxies);
    // Anyone can reach this route, so the body is read with a deadline
    // (`read_body`) instead of by the `Form` extractor, which would wait for a
    // stalled body forever. `Form` then parses the bytes, with its usual
    // content-type check and rejections.
    let (parts, body) = req.into_parts();
    let bytes = match crate::http::read_body(body, LOGIN_BODY_LIMIT).await {
        Ok(b) => b,
        Err(res) => return res,
    };
    let f = match Form::<LoginForm>::from_request(Request::from_parts(parts, bytes.into()), &state)
        .await
    {
        Ok(Form(f)) => f,
        Err(rejection) => return rejection.into_response(),
    };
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

/// `Session` first: without it, any client (curl sends no `Origin`, so it
/// passes the same-origin check) could revoke every session over and over.
/// An anonymous caller gets the extractor's redirect to `/login` instead.
pub(super) async fn logout(
    _session: Session,
    State(state): State<AppState>,
    jar: PrivateCookieJar,
) -> Response {
    // Revokes every session, not just this one: there is a single admin.
    if let Err(e) = auth::revoke_all_sessions(&state).await {
        tracing::error!(error = %e, "persisting the session epoch failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (end_session(jar), Redirect::to("/login")).into_response()
}
