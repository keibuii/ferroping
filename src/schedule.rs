//! Schedule math: when is the next ping expected, and when does a check go down?
//!
//! Everything here is a *pure function*: no I/O, no clock, no shared state. That
//! makes the trickiest rules easy to unit-test.
//!
//! Rust concepts shown here: `Option` combinators (`map`, `min`), `Result` with a
//! custom error enum (`thiserror`), and pattern matching on enums.

use std::str::FromStr;

use chrono::{DateTime, Duration, Utc};
use croner::Cron;
use croner::parser::{CronParser, Seconds};

use crate::model::{Check, Schedule, Status};

/// Largest allowed period / grace: one year.
pub const MAX_SECS: i64 = 31_536_000;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ScheduleError {
    #[error("invalid cron expression: {0}")]
    InvalidCron(String),
    #[error("invalid timezone: {0}")]
    InvalidTimezone(String),
    #[error("{0} is out of range")]
    OutOfRange(&'static str),
}

fn parser() -> CronParser {
    // Healthchecks-compatible: classic 5-field expressions only.
    CronParser::builder().seconds(Seconds::Disallowed).build()
}

/// Validate a cron expression and timezone name.
pub fn parse_cron(expr: &str, tz: &str) -> Result<(String, chrono_tz::Tz), ScheduleError> {
    let tz = chrono_tz::Tz::from_str(tz).map_err(|_| ScheduleError::InvalidTimezone(tz.into()))?;
    let cron = parser()
        .parse(expr)
        .map_err(|e| ScheduleError::InvalidCron(format!("{expr}: {e}")))?;
    // Parsing alone accepts dates that never occur (30 February): a check
    // with such a schedule would never be due, and so never alert.
    cron.find_next_occurrence(&chrono::Utc::now().with_timezone(&tz), false)
        .map_err(|_| ScheduleError::InvalidCron(format!("{expr}: this schedule never runs")))?;
    Ok((expr.trim().to_string(), tz))
}

pub fn validate_period(secs: i64) -> Result<(), ScheduleError> {
    if (1..=MAX_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScheduleError::OutOfRange("period"))
    }
}

pub fn validate_grace(secs: i64) -> Result<(), ScheduleError> {
    if (0..=MAX_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScheduleError::OutOfRange("grace"))
    }
}

/// The next time a ping is expected, strictly after `after`.
pub fn next_expected(
    schedule: &Schedule,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, ScheduleError> {
    match schedule {
        Schedule::Period { period } => Ok(after + *period),
        Schedule::Cron { expr, tz } => {
            let cron: Cron = parser()
                .parse(expr)
                .map_err(|e| ScheduleError::InvalidCron(e.to_string()))?;
            let local = after.with_timezone(tz);
            let next = cron
                .find_next_occurrence(&local, false)
                .map_err(|e| ScheduleError::InvalidCron(e.to_string()))?;
            Ok(next.with_timezone(&Utc))
        }
    }
}

/// Is a job currently running (a start ping newer than the last completion)?
pub fn is_running(check: &Check) -> bool {
    match (check.last_start_at, check.last_ping_at) {
        (Some(start), Some(ping)) => start > ping,
        (Some(_), None) => true,
        _ => false,
    }
}

/// When the check goes down if nothing else arrives, or `None` if it cannot.
pub fn deadline(check: &Check) -> Option<DateTime<Utc>> {
    let running_deadline = if is_running(check) {
        check.last_start_at.map(|s| s + check.grace)
    } else {
        None
    };
    match check.status {
        Status::Down | Status::Paused => None,
        Status::New => running_deadline,
        Status::Up => {
            let scheduled = check
                .last_ping_at
                .and_then(|p| next_expected(&check.schedule, p).ok())
                .map(|e| e + check.grace);
            match (scheduled, running_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            }
        }
    }
}

/// Convenience for building a period schedule from seconds.
pub fn period_secs(secs: i64) -> Schedule {
    Schedule::Period {
        period: Duration::seconds(secs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Check, Schedule, Status};
    use chrono::{Datelike, Duration, TimeZone, Timelike, Utc};

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, h, m, s).unwrap()
    }

    fn check(schedule: Schedule, status: Status) -> Check {
        Check::new_for_test(schedule, Duration::seconds(60), status)
    }

    #[test]
    fn period_deadline_is_last_ping_plus_period_plus_grace() {
        let mut c = check(period_secs(300), Status::Up);
        c.last_ping_at = Some(t(12, 0, 0));
        assert_eq!(deadline(&c), Some(t(12, 6, 0)));
    }

    #[test]
    fn new_paused_and_down_checks_have_no_deadline_unless_running() {
        for st in [Status::New, Status::Paused, Status::Down] {
            let mut c = check(period_secs(300), st);
            c.last_ping_at = Some(t(12, 0, 0));
            assert_eq!(deadline(&c), None, "{st:?}");
        }
    }

    #[test]
    fn running_job_deadline_is_min_of_start_plus_grace_and_schedule() {
        let mut c = check(period_secs(3600), Status::Up);
        c.last_ping_at = Some(t(12, 0, 0));
        c.last_start_at = Some(t(12, 10, 0));
        assert_eq!(deadline(&c), Some(t(12, 11, 0)));
    }

    #[test]
    fn new_check_with_start_gets_start_plus_grace() {
        let mut c = check(period_secs(3600), Status::New);
        c.last_start_at = Some(t(12, 0, 0));
        assert_eq!(deadline(&c), Some(t(12, 1, 0)));
    }

    #[test]
    fn start_older_than_last_ping_is_not_running() {
        let mut c = check(period_secs(3600), Status::Up);
        c.last_start_at = Some(t(11, 59, 0));
        c.last_ping_at = Some(t(12, 0, 0));
        assert_eq!(deadline(&c), Some(t(13, 1, 0)));
    }

    #[test]
    fn cron_deadline_uses_timezone() {
        let (expr, tz) = parse_cron("0 9 * * *", "Asia/Ho_Chi_Minh").unwrap();
        let mut c = check(Schedule::Cron { expr, tz }, Status::Up);
        c.last_ping_at = Some(Utc.with_ymd_and_hms(2026, 12, 2, 1, 30, 0).unwrap());
        assert_eq!(
            deadline(&c),
            Some(Utc.with_ymd_and_hms(2026, 12, 2, 2, 1, 0).unwrap())
        );
    }

    #[test]
    fn cron_across_dst_gap_does_not_panic() {
        let (expr, tz) = parse_cron("30 2 * * *", "America/New_York").unwrap();
        let after = Utc.with_ymd_and_hms(2026, 3, 8, 6, 0, 0).unwrap();
        let next = next_expected(&Schedule::Cron { expr, tz }, after).unwrap();
        assert!(next > after);
        // 02:30 does not exist on 2026-03-08 in New York: expect the first valid
        // time after the gap (03:00 local) or the next day's 02:30.
        let local = next.with_timezone(&tz);
        assert!(
            (local.day() == 8 && local.hour() == 3) || (local.day() == 9 && local.hour() == 2),
            "got {local}"
        );
    }

    #[test]
    fn next_expected_is_strictly_after() {
        let (expr, tz) = parse_cron("0 9 * * *", "UTC").unwrap();
        let at_nine = Utc.with_ymd_and_hms(2026, 12, 2, 9, 0, 0).unwrap();
        let next = next_expected(&Schedule::Cron { expr, tz }, at_nine).unwrap();
        assert_eq!(next, at_nine + Duration::days(1));
    }

    /// An expression that parses but can never fire (30 February, 31 April)
    /// would give a check that is never scheduled and never alerts. Reject it
    /// when the check is created. A rare but real date (29 February) is fine.
    #[test]
    fn cron_that_never_fires_is_rejected() {
        for expr in ["0 0 30 2 *", "0 0 31 4 *"] {
            assert!(
                matches!(parse_cron(expr, "UTC"), Err(ScheduleError::InvalidCron(_))),
                "{expr} was accepted"
            );
        }
        assert!(parse_cron("0 0 29 2 *", "UTC").is_ok());
    }

    #[test]
    fn invalid_cron_and_tz_are_rejected() {
        assert!(matches!(
            parse_cron("not a cron", "UTC"),
            Err(ScheduleError::InvalidCron(_))
        ));
        assert!(matches!(
            parse_cron("* * * * * *", "UTC"),
            Err(ScheduleError::InvalidCron(_))
        ));
        assert!(matches!(
            parse_cron("* * * * *", "Mars/Base"),
            Err(ScheduleError::InvalidTimezone(_))
        ));
    }

    #[test]
    fn period_and_grace_limits() {
        assert!(validate_period(0).is_err());
        assert!(validate_period(1).is_ok());
        assert!(validate_period(31_536_000).is_ok());
        assert!(validate_period(31_536_001).is_err());
        assert!(validate_grace(0).is_ok());
        assert!(validate_grace(-1).is_err());
        assert!(validate_grace(31_536_001).is_err());
    }
}
