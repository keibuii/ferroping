//! Notification channel persistence: the `channels` table and `ChannelKind`.
//!
//! A channel's `config` is a JSON value whose shape depends on its kind; it is
//! stored as text and checked when it is read back or used (the table has no
//! SQL `CHECK` on `kind`, so a new kind needs no migration).
//!
//! Rust concepts shown here:
//! - An `enum` with `Display` and `FromStr` impls, so the same kind converts to
//!   and from its stored text, and `?` can use the parse error.
//! - `serde` derives (`Serialize`, `Deserialize`, `rename_all`) for the JSON shape.
//! - `Option<T>` as the result of a lookup that may find nothing (`get`), and a
//!   `bool` result ("did a row change?") for update and delete.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{DbError, DbResult, SqlitePool, parse_enum, parse_ts, parse_uuid, ts};
use crate::domain::model::{ChannelId, ParseEnumError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Webhook,
    Telegram,
    Slack,
    Discord,
}

impl ChannelKind {
    pub const ALL: [ChannelKind; 4] = [
        ChannelKind::Webhook,
        ChannelKind::Telegram,
        ChannelKind::Slack,
        ChannelKind::Discord,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            ChannelKind::Webhook => "webhook",
            ChannelKind::Telegram => "telegram",
            ChannelKind::Slack => "slack",
            ChannelKind::Discord => "discord",
        }
    }
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChannelKind {
    type Err = ParseEnumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ChannelKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| ParseEnumError(s.to_string()))
    }
}

/// A configured notification channel.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelRow {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    /// Kind-specific settings, e.g. `{"url": "..."}` for a webhook.
    pub config: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

pub(crate) fn row_to_channel(
    id: &str,
    name: String,
    kind: &str,
    config: &str,
    created_at: &str,
) -> DbResult<ChannelRow> {
    Ok(ChannelRow {
        id: parse_uuid(id)?,
        name,
        kind: parse_enum(kind)?,
        config: serde_json::from_str(config).map_err(|e| DbError::Corrupt(e.to_string()))?,
        created_at: parse_ts(created_at)?,
    })
}

pub async fn insert(pool: &SqlitePool, c: &ChannelRow) -> DbResult<()> {
    let id = c.id.to_string();
    let kind = c.kind.as_str();
    let config = c.config.to_string();
    let created = ts(c.created_at);
    sqlx::query!(
        "INSERT INTO channels (id, name, kind, config, created_at) VALUES (?, ?, ?, ?, ?)",
        id,
        c.name,
        kind,
        config,
        created
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Update name and config (the kind never changes).
pub async fn update(pool: &SqlitePool, c: &ChannelRow) -> DbResult<bool> {
    let id = c.id.to_string();
    let config = c.config.to_string();
    let n = sqlx::query!(
        "UPDATE channels SET name = ?, config = ? WHERE id = ?",
        c.name,
        config,
        id
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

pub async fn delete(pool: &SqlitePool, id: ChannelId) -> DbResult<bool> {
    let id = id.to_string();
    let n = sqlx::query!("DELETE FROM channels WHERE id = ?", id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n > 0)
}

pub async fn list(pool: &SqlitePool) -> DbResult<Vec<ChannelRow>> {
    sqlx::query!(
        "SELECT id, name, kind, config, created_at FROM channels ORDER BY created_at, name"
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| row_to_channel(&r.id, r.name, &r.kind, &r.config, &r.created_at))
    .collect()
}

pub async fn get(pool: &SqlitePool, id: ChannelId) -> DbResult<Option<ChannelRow>> {
    let id = id.to_string();
    sqlx::query!(
        "SELECT id, name, kind, config, created_at FROM channels WHERE id = ?",
        id
    )
    .fetch_optional(pool)
    .await?
    .map(|r| row_to_channel(&r.id, r.name, &r.kind, &r.config, &r.created_at))
    .transpose()
}
