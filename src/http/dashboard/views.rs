//! Display-ready view models and the formatting helpers behind them.
//!
//! Rust concepts shown here:
//! - "View model" structs of plain strings: all formatting happens in Rust, so
//!   the askama templates stay free of logic.
//! - `impl From<&Row> for Item`: a cheap, infallible conversion that borrows
//!   its source instead of consuming it.
//! - `match` on integer ranges (`0..60`) to pick a unit.

use chrono::{DateTime, Utc};

use crate::db::channels::{ChannelKind, ChannelRow};
use crate::domain::model::{Check, Schedule};
use crate::domain::schedule;

/// "5m", "3h", "2d" — compact human durations.
pub(super) fn human(secs: i64) -> String {
    let s = secs.abs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

pub(super) fn ago(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> String {
    match t {
        None => "never".into(),
        Some(t) => format!("{} ago", human((now - t).num_seconds())),
    }
}

pub(super) fn until(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> String {
    match t {
        None => "—".into(),
        Some(t) if t <= now => "overdue".into(),
        Some(t) => format!("in {}", human((t - now).num_seconds())),
    }
}

pub(super) fn describe_schedule(s: &Schedule) -> String {
    match s {
        Schedule::Period { period } => format!("every {}", human(period.num_seconds())),
        Schedule::Cron { expr, tz, .. } => format!("cron \"{expr}\" ({})", tz.name()),
    }
}

pub struct CheckRow {
    pub id: String,
    pub name: String,
    pub tags: String,
    pub status: &'static str,
    pub schedule: String,
    pub last_ping: String,
    pub next_due: String,
}

impl CheckRow {
    pub fn new(c: &Check, now: DateTime<Utc>) -> CheckRow {
        CheckRow {
            id: c.id.to_string(),
            name: c.name.clone(),
            tags: c.tags.join(" "),
            status: c.status.as_str(),
            schedule: describe_schedule(&c.schedule),
            last_ping: ago(now, c.last_ping_at),
            next_due: until(now, schedule::deadline(c)),
        }
    }
}

pub struct PingRow {
    pub kind: String,
    pub at: String,
    pub ago: String,
    pub remote_addr: String,
    pub duration: String,
    pub body: String,
}

pub struct FlipRow {
    pub from: &'static str,
    pub to: &'static str,
    pub at: String,
    pub reason: String,
}

pub struct ChannelOption {
    pub id: String,
    pub label: String,
    pub selected: bool,
}

pub struct ChannelItem {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub target: String,
}

impl From<&ChannelRow> for ChannelItem {
    fn from(c: &ChannelRow) -> Self {
        // Show where it goes without revealing secrets (tokens, webhook keys).
        let target = match c.kind {
            ChannelKind::Telegram => {
                let chat = c.config["chat_id"].as_str().unwrap_or("?");
                match c.config["message_thread_id"].as_i64() {
                    Some(topic) => format!("chat {chat}, topic {topic}"),
                    None => format!("chat {chat}"),
                }
            }
            _ => {
                let url = c.config["url"]
                    .as_str()
                    .or_else(|| c.config["webhook_url"].as_str())
                    .unwrap_or("");
                url.split('/').take(3).collect::<Vec<_>>().join("/")
            }
        };
        ChannelItem {
            id: c.id.to_string(),
            name: c.name.clone(),
            kind: c.kind.as_str(),
            target,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    #[test]
    fn human_durations() {
        assert_eq!(human(5), "5s");
        assert_eq!(human(300), "5m");
        assert_eq!(human(7200), "2h");
        assert_eq!(human(86_400 * 3), "3d");
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();
        assert_eq!(ago(now, None), "never");
        assert_eq!(ago(now, Some(now - Duration::minutes(3))), "3m ago");
        assert_eq!(until(now, Some(now + Duration::hours(2))), "in 2h");
        assert_eq!(until(now, Some(now - Duration::seconds(1))), "overdue");
    }
}
