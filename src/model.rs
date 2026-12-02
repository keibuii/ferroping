//! Core domain types: checks, statuses, schedules, pings and flips.
//!
//! Rust concepts shown here:
//! - `enum` with data (`Schedule::Period { .. }` / `Schedule::Cron { .. }`) — a
//!   value is exactly one variant, and `match` forces you to handle every case.
//! - Type aliases (`CheckId`, `PingKey`) for readability. Both are `Uuid`, so
//!   the compiler does not stop you mixing them up: the names tell the reader.
//! - `FromStr` / `as_str` for converting to and from the text stored in SQLite.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A check's public id: used in the API, dashboard URLs and alerts. The server
/// generates it and never reuses it. It is not a secret.
pub type CheckId = Uuid;
/// The secret part of a check's ping URL (`/ping/{key}`). Whoever knows it can
/// ping the check, so it appears only where the owner needs it.
pub type PingKey = Uuid;
/// A notification channel's id.
pub type ChannelId = Uuid;

/// Monitoring state of a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Created, never received a completion ping.
    New,
    Up,
    Down,
    /// Monitoring suspended until the next ping.
    Paused,
}

impl Status {
    pub const ALL: [Status; 4] = [Status::New, Status::Up, Status::Down, Status::Paused];

    pub fn as_str(&self) -> &'static str {
        match self {
            Status::New => "new",
            Status::Up => "up",
            Status::Down => "down",
            Status::Paused => "paused",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown value: {0}")]
pub struct ParseEnumError(pub String);

impl FromStr for Status {
    type Err = ParseEnumError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "new" => Ok(Status::New),
            "up" => Ok(Status::Up),
            "down" => Ok(Status::Down),
            "paused" => Ok(Status::Paused),
            other => Err(ParseEnumError(other.to_string())),
        }
    }
}

/// When a check expects its pings.
#[derive(Debug, Clone)]
pub enum Schedule {
    /// Every `period` after the previous ping.
    Period { period: Duration },
    /// On a 5-field cron expression evaluated in `tz`. `cron` is the parsed
    /// form of `expr`, built once so evaluating it never re-parses the text.
    /// The `Arc` makes cloning a check cheap (the parsed tree is shared).
    Cron {
        expr: String,
        tz: chrono_tz::Tz,
        cron: std::sync::Arc<croner::Cron>,
    },
}

/// `croner::Cron` has no `PartialEq`, and `expr` + `tz` already decide what
/// `cron` is, so two schedules are equal when those two agree.
impl PartialEq for Schedule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Schedule::Period { period: a }, Schedule::Period { period: b }) => a == b,
            (
                Schedule::Cron {
                    expr: e1, tz: t1, ..
                },
                Schedule::Cron {
                    expr: e2, tz: t2, ..
                },
            ) => e1 == e2 && t1 == t2,
            _ => false,
        }
    }
}

/// What a ping says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingKind {
    Success,
    Start,
    Fail,
    /// Log message only; never changes state.
    Log,
    /// Process exit code: 0 = success, anything else = failure.
    ExitCode(u8),
}

impl PingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PingKind::Success => "success",
            PingKind::Start => "start",
            PingKind::Fail => "fail",
            PingKind::Log => "log",
            PingKind::ExitCode(_) => "exit_code",
        }
    }

    /// A completion ends a run: success, fail or an exit code.
    pub fn is_completion(&self) -> bool {
        matches!(
            self,
            PingKind::Success | PingKind::Fail | PingKind::ExitCode(_)
        )
    }

    pub fn is_failure(&self) -> bool {
        match self {
            PingKind::Fail => true,
            PingKind::ExitCode(code) => *code != 0,
            _ => false,
        }
    }

    pub fn exit_code(&self) -> Option<u8> {
        match self {
            PingKind::ExitCode(c) => Some(*c),
            _ => None,
        }
    }

    /// Rebuild from the stored `kind` text and optional exit code.
    pub fn from_parts(kind: &str, exit_code: Option<i64>) -> Result<PingKind, ParseEnumError> {
        Ok(match kind {
            "success" => PingKind::Success,
            "start" => PingKind::Start,
            "fail" => PingKind::Fail,
            "log" => PingKind::Log,
            "exit_code" => PingKind::ExitCode(
                exit_code
                    .and_then(|c| u8::try_from(c).ok())
                    .ok_or_else(|| ParseEnumError("exit_code without code".into()))?,
            ),
            other => return Err(ParseEnumError(other.to_string())),
        })
    }
}

/// A monitored job or server: its configuration plus its runtime state.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub id: CheckId,
    pub ping_key: PingKey,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub schedule: Schedule,
    pub grace: Duration,
    pub status: Status,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub last_start_at: Option<DateTime<Utc>>,
    pub last_start_rid: Option<String>,
    pub last_duration_ms: Option<i64>,
    pub n_pings: i64,
    pub channel_ids: Vec<ChannelId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Check {
    /// A fresh check with status `New` and no pings.
    pub fn new(
        id: CheckId,
        ping_key: PingKey,
        name: impl Into<String>,
        schedule: Schedule,
        grace: Duration,
        now: DateTime<Utc>,
    ) -> Check {
        Check {
            id,
            ping_key,
            name: name.into(),
            description: String::new(),
            tags: Vec::new(),
            schedule,
            grace,
            status: Status::New,
            last_ping_at: None,
            last_start_at: None,
            last_start_rid: None,
            last_duration_ms: None,
            n_pings: 0,
            channel_ids: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    /// Test helper: a check with the given schedule, grace and status. Its
    /// `created_at` is a fixed instant, so tests never depend on the wall clock.
    #[cfg(test)]
    pub fn new_for_test(schedule: Schedule, grace: Duration, status: Status) -> Check {
        let mut c = Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "test",
            schedule,
            grace,
            DateTime::UNIX_EPOCH,
        );
        c.status = status;
        c
    }
}

/// A status transition of a check.
#[derive(Debug, Clone, PartialEq)]
pub struct Flip {
    pub check_id: CheckId,
    pub from: Status,
    pub to: Status,
    pub at: DateTime<Utc>,
    pub reason: String,
}

impl Flip {
    /// Only going down, and recovering from down, are worth a notification.
    pub fn should_notify(&self) -> bool {
        self.to == Status::Down || (self.from == Status::Down && self.to == Status::Up)
    }
}

/// Shorten a ping key for logs: the key is the ping secret, so never log it whole.
pub fn mask_id(id: &Uuid) -> String {
    let s = id.simple().to_string();
    format!("{}…", &s[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_notify_table() {
        use Status::*;
        let cases = [
            (Up, Down, true),
            (New, Down, true),
            (Down, Up, true),
            (New, Up, false),
            (Paused, Up, false),
            (Up, Paused, false),
            (Paused, New, false),
        ];
        for (from, to, expected) in cases {
            let f = Flip {
                check_id: Uuid::nil(),
                from,
                to,
                at: Utc::now(),
                reason: String::new(),
            };
            assert_eq!(f.should_notify(), expected, "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn mask_id_keeps_eight_chars() {
        let id: Uuid = "0f8fad5b-d9cb-469f-a165-70867728950e".parse().unwrap();
        assert_eq!(mask_id(&id), "0f8fad5b…");
    }

    #[test]
    fn exit_code_failure_rules() {
        assert!(!PingKind::ExitCode(0).is_failure());
        assert!(PingKind::ExitCode(3).is_failure());
        assert!(PingKind::Fail.is_failure());
        assert!(PingKind::Success.is_completion());
        assert!(!PingKind::Start.is_completion());
        assert!(!PingKind::Log.is_completion());
    }

    #[test]
    fn status_roundtrips_through_str() {
        for s in Status::ALL {
            assert_eq!(s.as_str().parse::<Status>().unwrap(), s);
        }
        assert!("nope".parse::<Status>().is_err());
    }

    #[test]
    fn ping_kind_roundtrips_through_parts() {
        for k in [
            PingKind::Success,
            PingKind::Start,
            PingKind::Fail,
            PingKind::Log,
            PingKind::ExitCode(7),
        ] {
            let code = k.exit_code().map(i64::from);
            assert_eq!(PingKind::from_parts(k.as_str(), code).unwrap(), k);
        }
    }
}
