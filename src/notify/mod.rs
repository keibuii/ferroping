//! Sending notifications to Webhook, Telegram, Slack and Discord.
//!
//! Rust concepts shown here:
//! - A trait (`Notifier`) with one implementation per channel kind, used through
//!   a trait object (`Box<dyn Notifier>`) so the dispatcher doesn't care which
//!   kind it is talking to.
//! - `#[async_trait]`: async methods in a trait that must be usable as `dyn`.
//! - `serde` to turn the stored JSON config into a typed struct per kind.

pub mod dispatcher;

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

use crate::db::channels::ChannelKind;
use crate::model::{CheckId, Status};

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
    /// A synthetic notification used by the "Test" button.
    pub fn test(channel_name: &str) -> Notification {
        Notification {
            check_id: uuid::Uuid::nil(),
            check_name: channel_name.to_string(),
            status: Status::Up,
            previous: Status::Up,
            at: Utc::now(),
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
    #[error("endpoint answered HTTP {0}: {1}")]
    Status(u16, String),
    #[error("timed out")]
    Timeout,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub chat_id: String,
    /// Override for tests or self-hosted Bot API servers.
    pub api_base: Option<String>,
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

fn check_url(u: &str) -> Result<(), NotifyError> {
    if u.starts_with("http://") || u.starts_with("https://") {
        Ok(())
    } else {
        Err(NotifyError::InvalidConfig(format!(
            "not an http(s) URL: {u}"
        )))
    }
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    body: &serde_json::Value,
) -> Result<(), NotifyError> {
    let res = http
        .post(url)
        .json(body)
        .send()
        .await
        // `without_url`: the URL may contain a secret (bot token, webhook key).
        .map_err(|e| NotifyError::Http(e.without_url().to_string()))?;
    let status = res.status();
    if status.is_success() {
        Ok(())
    } else {
        let text: String = res
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        Err(NotifyError::Status(status.as_u16(), text))
    }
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
        post_json(
            http,
            &url,
            &json!({ "chat_id": self.chat_id, "text": n.text() }),
        )
        .await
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
pub fn build_notifier(
    kind: ChannelKind,
    config: &serde_json::Value,
) -> Result<Box<dyn Notifier>, NotifyError> {
    Ok(match kind {
        ChannelKind::Webhook => {
            let c: WebhookConfig = parse(config)?;
            check_url(&c.url)?;
            Box::new(c)
        }
        ChannelKind::Telegram => {
            let c: TelegramConfig = parse(config)?;
            if c.bot_token.is_empty() || c.chat_id.is_empty() {
                return Err(NotifyError::InvalidConfig(
                    "bot_token and chat_id are required".into(),
                ));
            }
            if let Some(b) = &c.api_base {
                check_url(b)?;
            }
            Box::new(c)
        }
        ChannelKind::Slack => {
            let c: SlackConfig = parse(config)?;
            check_url(&c.webhook_url)?;
            Box::new(c)
        }
        ChannelKind::Discord => {
            let c: DiscordConfig = parse(config)?;
            check_url(&c.webhook_url)?;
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
) -> Result<(), NotifyError> {
    let notifier = build_notifier(kind, config)?;
    tokio::time::timeout(
        dispatcher::SEND_TIMEOUT,
        notifier.send(http, &Notification::test(name)),
    )
    .await
    .map_err(|_| NotifyError::Timeout)?
}

#[cfg(test)]
mod tests;
