//! Dashboard login: one admin password, a private (encrypted + authenticated)
//! session cookie holding the session's expiry, the session epoch and a
//! fingerprint of the admin password. Logout bumps the epoch and a password
//! change alters the fingerprint, so either revokes old cookies.
//!
//! Rust concepts shown here: an `AtomicU64` shared through an `Arc` (a lock-free
//! counter read on every request), middleware as a plain `async fn`, and
//! implementing an axum extractor (`FromRequestParts`) so a handler that takes
//! `Session` simply cannot run for logged-out users.

use std::path::Path;

use std::sync::atomic::Ordering;

use axum::extract::{FromRef, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::PrivateCookieJar;
use axum_extra::extract::cookie::{Cookie, Key, SameSite};
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::app::AppState;
use crate::common::config::Config;

pub const COOKIE_NAME: &str = "ferroping_session";
const SESSION_DAYS: i64 = 7;
/// Key of the session epoch in the `settings` table.
pub const EPOCH_KEY: &str = "session_epoch";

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
        #[cfg(unix)]
        crate::db::tighten(&path, 0o600)?;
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
            crate::http::rate_limit::secrets_match(given, expected)
        }
        _ => false,
    }
}

/// First 16 hex characters of SHA-256(admin password): changing the password
/// changes this, which invalidates every cookie signed under the old one.
fn password_fingerprint(cfg: &Config) -> String {
    let digest = Sha256::digest(cfg.admin_password.as_deref().unwrap_or("").as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Add a fresh session cookie to the jar.
pub fn start_session(state: &AppState, jar: PrivateCookieJar) -> PrivateCookieJar {
    let expires = state.clock.now().timestamp() + SESSION_DAYS * 86_400;
    let value = format!(
        "{expires}.{}.{}",
        state.session_epoch.load(Ordering::SeqCst),
        password_fingerprint(&state.cfg)
    );
    let cookie = Cookie::build((COOKIE_NAME, value))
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

/// Revoke every session: bump the epoch in memory and in the database. It takes
/// `config_lock` itself, so two logouts cannot write the stored value backwards.
pub async fn revoke_all_sessions(state: &AppState) -> crate::db::DbResult<()> {
    let _guard = state.config_lock.lock().await;
    let next = state.session_epoch.load(Ordering::SeqCst) + 1;
    crate::db::settings::set_u64(&state.pool, EPOCH_KEY, next).await?;
    state.session_epoch.store(next, Ordering::SeqCst);
    Ok(())
}

/// Does this cookie value (`expires.epoch.fp`) belong to a live session?
fn session_valid(value: &str, state: &AppState) -> bool {
    let mut parts = value.split('.');
    let (Some(exp), Some(epoch), Some(fp), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    exp.parse::<i64>()
        .is_ok_and(|e| e > state.clock.now().timestamp())
        && epoch
            .parse::<u64>()
            .is_ok_and(|e| e == state.session_epoch.load(Ordering::SeqCst))
        && crate::http::rate_limit::secrets_match(fp, &password_fingerprint(&state.cfg))
}

/// `scheme://host:port` with the scheme's default port made explicit, so
/// `https://a.example` and `https://a.example:443` compare equal.
pub fn normalize_origin(s: &str) -> Option<String> {
    let (scheme, rest) = s.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let host_port = rest.split(['/', '?', '#']).next()?;
    if host_port.is_empty() {
        return None;
    }
    let host_port = host_port.to_ascii_lowercase();
    let has_port = match host_port.rsplit_once(':') {
        Some((_, p)) => !p.contains(']') && !p.is_empty(),
        None => false,
    };
    if has_port {
        return Some(format!("{scheme}://{host_port}"));
    }
    let port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    Some(format!("{scheme}://{host_port}:{port}"))
}

/// Refuse cross-site form posts (CSRF). `SameSite=Lax` already helps; this is
/// the second layer. Non-browser clients send neither header and pass.
/// At most 256 chars of a client-supplied header, so a hostile value cannot bloat
/// the log line or the 403 body.
fn cap(s: &str) -> String {
    s.chars().take(256).collect()
}

pub async fn require_same_origin(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let h = req.headers();
    // `Err` carries what the browser sent, for the log and the message.
    let verdict: Result<(), String> = match h.get(header::ORIGIN).map(|v| v.to_str().ok()) {
        Some(Some(origin)) if normalize_origin(origin).as_deref() == Some(&*state.base_origin) => {
            Ok(())
        }
        Some(Some(origin)) => Err(format!("Origin {}", cap(origin))),
        Some(None) => Err("an unreadable Origin".into()),
        None => match h.get("sec-fetch-site").map(|v| v.to_str().ok()) {
            None | Some(Some("same-origin" | "none")) => Ok(()),
            Some(v) => Err(format!("Sec-Fetch-Site {}", cap(v.unwrap_or("?")))),
        },
    };
    match verdict {
        Ok(()) => next.run(req).await,
        Err(got) => {
            tracing::warn!(
                got = %got,
                expected = %state.base_origin,
                "cross-site request refused; base_url must match the address used in the browser"
            );
            (
                StatusCode::FORBIDDEN,
                format!(
                    "cross-site request refused: the request came from {got}, but base_url is \
                     {}. Set base_url (FERROPING_BASE_URL) to the address you use in the browser.",
                    state.base_origin
                ),
            )
                .into_response()
        }
    }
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
            .is_some_and(|c| session_valid(c.value(), state));
        if valid && state.cfg.admin_password.is_some() {
            Ok(Session)
        } else {
            Err(Redirect::to("/login").into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_origin;

    #[test]
    fn origins_compare_by_scheme_host_and_port() {
        let n = |s| normalize_origin(s);
        assert_eq!(n("https://A.example"), n("https://a.example:443/"));
        assert_eq!(n("http://a.example"), n("http://a.example:80"));
        assert_ne!(n("http://a.example"), n("https://a.example"));
        assert_ne!(n("http://a.example:8000"), n("http://a.example"));
        assert_eq!(n("null"), None);
    }
}
