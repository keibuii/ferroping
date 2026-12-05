//! Sending notifications to Webhook, Telegram, Slack and Discord.
//!
//! Rust concepts shown here:
//! - A trait (`Notifier`) with one implementation per channel kind, used through
//!   a trait object (`Box<dyn Notifier>`) so the dispatcher doesn't care which
//!   kind it is talking to.
//! - `#[async_trait]`: async methods in a trait that must be usable as `dyn`.
//! - `serde` to turn the stored JSON config into a typed struct per kind.

pub mod ca_roots;
pub mod dispatcher;
pub mod target;

/// Version of the webhook JSON payload, sent as its `"version"` field.
///
/// Receivers can rely on every field of a version staying the same. Adding a
/// field is not a breaking change; removing, renaming or changing the meaning
/// of one is, and bumps this number.
pub const WEBHOOK_VERSION: u32 = 1;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;

use crate::common::clock::Clock;
use crate::db::channels::ChannelKind;
use crate::domain::model::{CheckId, Status};
pub use target::{TargetPolicy, check_url};

/// What happened, in a form every channel can render.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub check_id: CheckId,
    pub check_name: String,
    pub status: Status,
    pub previous: Status,
    pub at: DateTime<Utc>,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub reason: String,
    /// Link to the check in the dashboard.
    pub url: Option<String>,
    /// A test message sent from the dashboard/API, not a real status change.
    pub is_test: bool,
}

impl Notification {
    /// A synthetic notification used by the "Test" button. `now` comes from the
    /// caller's `Clock`.
    pub fn test(channel_name: &str, now: DateTime<Utc>) -> Notification {
        Notification {
            check_id: uuid::Uuid::nil(),
            check_name: channel_name.to_string(),
            status: Status::Up,
            previous: Status::Up,
            at: now,
            last_ping_at: None,
            reason: "test notification from ferroping".into(),
            url: None,
            is_test: true,
        }
    }

    /// Human-readable one-message summary.
    pub fn text(&self) -> String {
        if self.is_test {
            return format!(
                "✅ ferroping test notification for channel \"{}\"",
                self.check_name
            );
        }
        let last = self
            .last_ping_at
            .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| "never".into());
        let mut s = match self.status {
            Status::Down => format!(
                "🔴 {} is DOWN ({}). Last ping: {last}.",
                self.check_name, self.reason
            ),
            _ => format!("🟢 {} is UP again. Last ping: {last}.", self.check_name),
        };
        if let Some(url) = &self.url {
            s.push('\n');
            s.push_str(url);
        }
        s
    }

    /// The same message for Telegram, as HTML (`parse_mode: "HTML"`): the
    /// check name in bold and the dashboard link as a link. Every value from
    /// outside is escaped, so a check named `<b>` shows as typed.
    pub fn telegram_html(&self) -> String {
        if self.is_test {
            return format!(
                "✅ ferroping test notification for channel <b>{}</b>",
                html_escape(&self.check_name)
            );
        }
        let last = self
            .last_ping_at
            .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| "never".into());
        let name = html_escape(&self.check_name);
        let mut s = match self.status {
            Status::Down => format!(
                "🔴 <b>{name}</b> is DOWN\nReason: {}\nLast ping: {last}",
                html_escape(&self.reason)
            ),
            _ => format!("🟢 <b>{name}</b> is UP again\nLast ping: {last}"),
        };
        if let Some(url) = &self.url {
            s.push_str(&format!(
                "\n<a href=\"{}\">Open in ferroping</a>",
                html_escape(url)
            ));
        }
        s
    }

    fn webhook_json(&self) -> serde_json::Value {
        json!({
            "version": WEBHOOK_VERSION,
            "event": if self.is_test { "test" } else { "flip" },
            "check_id": self.check_id,
            "check_name": self.check_name,
            "status": self.status,
            "previous_status": self.previous,
            "at": self.at,
            "last_ping_at": self.last_ping_at,
            "reason": self.reason,
            "url": self.url,
            "text": self.text(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error("invalid channel config: {0}")]
    InvalidConfig(String),
    #[error("request failed: {0}")]
    Http(String),
    /// A non-2xx answer. The body is never read or shown: it could hold
    /// whatever the endpoint (or an internal service a redirect led to) said,
    /// and echoing it to users would turn ferroping into a way to read it.
    #[error("endpoint answered HTTP {0}")]
    Status(u16),
    /// The target address is not allowed by the SSRF guard (see `target`).
    #[error("{0}")]
    Blocked(String),
    #[error("timed out")]
    Timeout,
    /// HTTP 429: the endpoint asks us to slow down, for `retry_after` if it said.
    #[error("rate limited by the endpoint")]
    RateLimited {
        retry_after: Option<std::time::Duration>,
    },
}

/// One way of delivering a notification.
#[async_trait]
pub trait Notifier: Send + Sync {
    async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    pub url: String,
}

/// Escape text for Telegram's HTML mode, which knows only these four entities.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub chat_id: String,
    /// The topic of a forum supergroup to post in. Without it, messages go to
    /// the chat itself (in a forum, its General topic).
    pub message_thread_id: Option<i64>,
    /// Override for tests or self-hosted Bot API servers.
    pub api_base: Option<String>,
}

/// What stands in for the secret part of a Telegram bot token in API answers.
const REDACTED: &str = "***";

/// A bot token with its secret part hidden: `123456:ABC-def` becomes
/// `123456:***`. The part before the colon is the bot's public user id, kept so
/// you can tell bots apart.
fn redact_token(token: &str) -> String {
    match token.split_once(':') {
        Some((bot_id, _)) => format!("{bot_id}:{REDACTED}"),
        None => REDACTED.to_string(),
    }
}

/// A channel config as the API shows it: secrets the API never needs to give
/// back are hidden. Today that is the Telegram bot token.
pub fn redact_config(kind: ChannelKind, config: &serde_json::Value) -> serde_json::Value {
    let mut out = config.clone();
    if kind == ChannelKind::Telegram
        && let Some(t) = out.get("bot_token").and_then(|t| t.as_str())
    {
        out["bot_token"] = json!(redact_token(t));
    }
    out
}

/// A config sent to update a channel, with the stored secret put back where
/// the new one is left out or is the redacted form `redact_config` showed. So
/// a client can read a channel, change one field and send it back.
pub fn keep_secrets(
    kind: ChannelKind,
    old: &serde_json::Value,
    new: serde_json::Value,
) -> serde_json::Value {
    let mut new = new;
    if kind != ChannelKind::Telegram {
        return new;
    }
    let Some(old_token) = old.get("bot_token").and_then(|t| t.as_str()) else {
        return new;
    };
    let keep = match new.get("bot_token") {
        None | Some(serde_json::Value::Null) => true,
        Some(t) => t.as_str() == Some(redact_token(old_token).as_str()),
    };
    if keep && let Some(obj) = new.as_object_mut() {
        obj.insert("bot_token".into(), json!(old_token));
    }
    new
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlackConfig {
    pub webhook_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    pub webhook_url: String,
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), NotifyError> {
    let res = http.post(url).json(body).send().await.map_err(send_error)?;
    let status = res.status();
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        // Read the header before the body, which consumes the response. An HTTP
        // date is the remote server's real time, so it is compared with the real
        // `SystemClock`, not the injectable one.
        let header = res
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| parse_retry_after(v, crate::common::clock::SystemClock.now().into()));
        // Telegram sends the wait in its JSON body instead of the header.
        // That is the only body we ever read, and only its first few KiB.
        let retry_after = match header {
            Some(h) => Some(h),
            None => telegram_retry_after(&read_capped(res, RATE_LIMIT_BODY_CAP).await),
        };
        return Err(NotifyError::RateLimited { retry_after });
    }
    // Any other failure: drop the response unread (see `NotifyError::Status`).
    Err(NotifyError::Status(status.as_u16()))
}

/// The most of a 429 body we read looking for Telegram's `retry_after`.
const RATE_LIMIT_BODY_CAP: usize = 8 * 1024;

/// Read at most `cap` bytes of a body, chunk by chunk, so a huge (or endless)
/// body cannot make us buffer it all. A cut-off body just fails to parse.
async fn read_capped(mut res: reqwest::Response, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        let room = cap - buf.len();
        buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if buf.len() >= cap {
            break;
        }
    }
    buf
}

/// Turn a failed `send()` into our error type.
///
/// The guard's refusals (from the DNS resolver or the redirect policy) come
/// back wrapped inside reqwest's and hyper's own errors, so we walk the
/// `source()` chain looking for a `BlockedTarget`.
fn send_error(e: reqwest::Error) -> NotifyError {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(c) = cause {
        if let Some(b) = c.downcast_ref::<target::BlockedTarget>() {
            return NotifyError::Blocked(b.to_string());
        }
        cause = c.source();
    }
    // `without_url`: the URL may contain a secret (bot token, webhook key).
    NotifyError::Http(e.without_url().to_string())
}

/// Parse a `Retry-After` value: either a number of seconds or an HTTP date
/// (RFC 9110 §10.2.3). A date is turned into "how long from `now`"; a date in
/// the past means "no wait". Anything else gives `None`.
fn parse_retry_after(value: &str, now: std::time::SystemTime) -> Option<std::time::Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(std::time::Duration::from_secs(secs));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    // `duration_since` fails when `at` is before `now`: the wait is over.
    let wait = at.duration_since(now).unwrap_or_default();
    // Round up to whole seconds (the date's resolution), so we never come
    // back a fraction of a second too early.
    let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    Some(std::time::Duration::from_secs(secs))
}

/// `parameters.retry_after` (seconds) from a Telegram Bot API error body.
fn telegram_retry_after(body: &[u8]) -> Option<std::time::Duration> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let secs = v.get("parameters")?.get("retry_after")?.as_u64()?;
    Some(std::time::Duration::from_secs(secs))
}

#[async_trait]
impl Notifier for WebhookConfig {
    async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError> {
        post_json(http, &self.url, &n.webhook_json()).await
    }
}

#[async_trait]
impl Notifier for TelegramConfig {
    async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError> {
        let base = self
            .api_base
            .as_deref()
            .unwrap_or("https://api.telegram.org");
        let url = format!(
            "{}/bot{}/sendMessage",
            base.trim_end_matches('/'),
            self.bot_token
        );
        let mut body = json!({
            "chat_id": self.chat_id,
            "text": n.telegram_html(),
            "parse_mode": "HTML",
            // The link is to our own dashboard; a preview card adds nothing.
            "link_preview_options": { "is_disabled": true },
            // Recoveries arrive without a sound; a Down (and a test) rings.
            "disable_notification": n.status == Status::Up && !n.is_test,
        });
        if let Some(thread) = self.message_thread_id {
            body["message_thread_id"] = json!(thread);
        }
        post_json(http, &url, &body).await
    }
}

#[async_trait]
impl Notifier for SlackConfig {
    async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError> {
        post_json(http, &self.webhook_url, &json!({ "text": n.text() })).await
    }
}

#[async_trait]
impl Notifier for DiscordConfig {
    async fn send(&self, http: &reqwest::Client, n: &Notification) -> Result<(), NotifyError> {
        post_json(http, &self.webhook_url, &json!({ "content": n.text() })).await
    }
}

fn parse<T: for<'de> Deserialize<'de>>(config: &serde_json::Value) -> Result<T, NotifyError> {
    serde_json::from_value(config.clone()).map_err(|e| NotifyError::InvalidConfig(e.to_string()))
}

/// Build the notifier for a channel; also used to validate configs from the API.
///
/// `policy` decides which IP-literal targets are allowed (see `target`). This
/// runs both when a channel is saved and before every send, so a channel saved
/// under a looser policy is still refused after the policy is tightened.
pub fn build_notifier(
    kind: ChannelKind,
    config: &serde_json::Value,
    policy: TargetPolicy,
) -> Result<Box<dyn Notifier>, NotifyError> {
    Ok(match kind {
        ChannelKind::Webhook => {
            let c: WebhookConfig = parse(config)?;
            check_url(&c.url, policy)?;
            Box::new(c)
        }
        ChannelKind::Telegram => {
            let c: TelegramConfig = parse(config)?;
            if c.bot_token.is_empty() || c.chat_id.is_empty() {
                return Err(NotifyError::InvalidConfig(
                    "bot_token and chat_id are required".into(),
                ));
            }
            if c.bot_token.contains(REDACTED) {
                return Err(NotifyError::InvalidConfig(
                    "bot_token is the hidden form shown by the API; send the real token".into(),
                ));
            }
            if c.message_thread_id.is_some_and(|t| t <= 0) {
                return Err(NotifyError::InvalidConfig(
                    "message_thread_id must be a positive number".into(),
                ));
            }
            if let Some(b) = &c.api_base {
                check_url(b, policy)?;
            }
            Box::new(c)
        }
        ChannelKind::Slack => {
            let c: SlackConfig = parse(config)?;
            check_url(&c.webhook_url, policy)?;
            Box::new(c)
        }
        ChannelKind::Discord => {
            let c: DiscordConfig = parse(config)?;
            check_url(&c.webhook_url, policy)?;
            Box::new(c)
        }
    })
}

/// Send a test message through a channel configuration.
pub async fn send_test(
    http: &reqwest::Client,
    kind: ChannelKind,
    config: &serde_json::Value,
    name: &str,
    policy: TargetPolicy,
    now: DateTime<Utc>,
) -> Result<(), NotifyError> {
    let notifier = build_notifier(kind, config, policy)?;
    tokio::time::timeout(
        dispatcher::SEND_TIMEOUT,
        notifier.send(http, &Notification::test(name, now)),
    )
    .await
    .map_err(|_| NotifyError::Timeout)?
}

#[cfg(test)]
mod tests;
