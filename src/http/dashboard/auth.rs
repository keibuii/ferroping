//! Dashboard login: one admin password, a private (encrypted + authenticated)
//! session cookie holding the session's expiry time.
//!
//! Rust concepts shown here: implementing an axum extractor (`FromRequestParts`)
//! so a handler that takes `Session` simply cannot run for logged-out users.

use std::path::Path;

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::PrivateCookieJar;
use axum_extra::extract::cookie::{Cookie, Key, SameSite};
use base64::Engine;
use subtle::ConstantTimeEq;

use crate::app::AppState;
use crate::config::Config;

pub const COOKIE_NAME: &str = "ferroping_session";
const SESSION_DAYS: i64 = 7;

impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Key {
        state.cookie_key.clone()
    }
}

/// Load the cookie key from config, or from `data_dir/secret.key`, creating it
/// on first start so sessions survive restarts.
pub fn load_or_create_key(cfg: &Config) -> anyhow::Result<Key> {
    if let Some(b64) = &cfg.secret_key {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| anyhow::anyhow!("FERROPING_SECRET_KEY is not valid base64: {e}"))?;
        anyhow::ensure!(
            bytes.len() >= 64,
            "FERROPING_SECRET_KEY must decode to at least 64 bytes"
        );
        return Ok(Key::from(&bytes));
    }
    let path = cfg.data_dir.join("secret.key");
    if path.exists() {
        let bytes = std::fs::read(&path)?;
        anyhow::ensure!(bytes.len() >= 64, "{} is too short", path.display());
        return Ok(Key::from(&bytes));
    }
    let key = Key::generate();
    write_private(&path, key.master())?;
    Ok(key)
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// Is `given` the configured admin password? Always false when none is set.
pub fn password_ok(cfg: &Config, given: &str) -> bool {
    match cfg.admin_password.as_deref() {
        Some(expected) if !expected.is_empty() => {
            given.as_bytes().ct_eq(expected.as_bytes()).into()
        }
        _ => false,
    }
}

/// Add a fresh session cookie to the jar.
pub fn start_session(state: &AppState, jar: PrivateCookieJar) -> PrivateCookieJar {
    let expires = state.clock.now().timestamp() + SESSION_DAYS * 86_400;
    let cookie = Cookie::build((COOKIE_NAME, expires.to_string()))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.cfg.is_https())
        .build();
    jar.add(cookie)
}

pub fn end_session(jar: PrivateCookieJar) -> PrivateCookieJar {
    jar.remove(Cookie::build(COOKIE_NAME).path("/").build())
}

/// Proof that the request comes from a logged-in admin.
pub struct Session;

impl FromRequestParts<AppState> for Session {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Building the jar cannot fail (its error type is `Infallible`).
        let Ok(jar) = PrivateCookieJar::<Key>::from_request_parts(parts, state).await;
        let valid = jar
            .get(COOKIE_NAME)
            .and_then(|c| c.value().parse::<i64>().ok())
            .is_some_and(|exp| exp > state.clock.now().timestamp());
        if valid && state.cfg.admin_password.is_some() {
            Ok(Session)
        } else {
            Err(Redirect::to("/login").into_response())
        }
    }
}
