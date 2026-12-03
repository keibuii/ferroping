//! Schedule math: when is the next ping expected, and when does a check go down?
//!
//! Everything here is a *pure function*: no I/O, no clock, no shared state. That
//! makes the trickiest rules easy to unit-test.
//!
//! Rust concepts shown here: `Option` combinators (`map`, `min`), `Result` with a
//! custom error enum (`thiserror`), `unwrap_or_else` to turn an error into a
//! fallback value, and pattern matching on enums.

use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{DateTime, Duration, Utc};
use croner::parser::{CronParser, Seconds};

use crate::domain::model::{Check, Schedule, Status};

/// Largest allowed period / grace: one year.
pub const MAX_SECS: i64 = 31_536_000;
/// Smallest allowed period, the same as Healthchecks. A shorter period would
/// make a check flap on ordinary network jitter.
pub const MIN_PERIOD_SECS: i64 = 60;
/// Smallest allowed grace, the same as Healthchecks.
pub const MIN_GRACE_SECS: i64 = 60;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ScheduleError {
    #[error("invalid cron expression: {0}")]
    InvalidCron(String),
    #[error("invalid timezone: {0}")]
    InvalidTimezone(String),
    #[error("{0} must be between {1} and {2} seconds")]
    OutOfRange(&'static str, i64, i64),
}

fn parser() -> CronParser {
    // Healthchecks-compatible: classic 5-field expressions only.
    CronParser::builder().seconds(Seconds::Disallowed).build()
}

/// Parse a cron expression and timezone name into a `Schedule`, once.
/// Checks syntax and timezone only. Used when loading from the database,
/// where a stored schedule must still load even if it cannot fire.
pub fn compile_cron(expr: &str, tz: &str) -> Result<Schedule, ScheduleError> {
    let tz = chrono_tz::Tz::from_str(tz).map_err(|_| ScheduleError::InvalidTimezone(tz.into()))?;
    let cron = parser()
        .parse(expr)
        .map_err(|e| ScheduleError::InvalidCron(format!("{expr}: {e}")))?;
    Ok(Schedule::Cron {
        expr: expr.trim().to_string(),
        tz,
        cron: Arc::new(cron),
    })
}

/// Like `compile_cron`, and also rejects an expression that never runs,
/// searching from `now`. Used by the API and dashboard for new input. `now`
/// is a parameter (not the wall clock) so the caller's clock decides.
pub fn parse_cron(expr: &str, tz: &str, now: DateTime<Utc>) -> Result<Schedule, ScheduleError> {
    let schedule = compile_cron(expr, tz)?;
    // Parsing alone accepts dates that never occur (30 February): a check
    // with such a schedule would never be due, and so never alert.
    next_expected(&schedule, now)
        .map_err(|_| ScheduleError::InvalidCron(format!("{expr}: this schedule never runs")))?;
    Ok(schedule)
}

pub fn validate_period(secs: i64) -> Result<(), ScheduleError> {
    if (MIN_PERIOD_SECS..=MAX_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScheduleError::OutOfRange(
            "period",
            MIN_PERIOD_SECS,
            MAX_SECS,
        ))
    }
}

pub fn validate_grace(secs: i64) -> Result<(), ScheduleError> {
    if (MIN_GRACE_SECS..=MAX_SECS).contains(&secs) {
        Ok(())
    } else {
        Err(ScheduleError::OutOfRange("grace", MIN_GRACE_SECS, MAX_SECS))
    }
}

/// The next time a ping is expected, strictly after `after`.
pub fn next_expected(
    schedule: &Schedule,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, ScheduleError> {
    match schedule {
        Schedule::Period { period } => Ok(after + *period),
        Schedule::Cron { tz, cron, .. } => {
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
            let scheduled = check.last_ping_at.map(|p| {
                // If the schedule cannot be evaluated, do not silently drop
                // the deadline (the check would never alert). Count it, log
                // it, and expire grace after the last ping so it goes DOWN.
                let expected = next_expected(&check.schedule, p).unwrap_or_else(|e| {
                    tracing::error!(check = %check.id, error = %e, "cannot evaluate schedule; falling back to last ping + grace");
                    crate::common::metrics::SCHEDULE_ERRORS_TOTAL.fetch_add(1, Ordering::Relaxed);
                    p
                });
                expected + check.grace
            });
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
    use crate::domain::model::{Check, Schedule, Status};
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
        let s = parse_cron("0 9 * * *", "Asia/Ho_Chi_Minh", t(0, 0, 0)).unwrap();
        let mut c = check(s, Status::Up);
        c.last_ping_at = Some(Utc.with_ymd_and_hms(2026, 12, 2, 1, 30, 0).unwrap());
        assert_eq!(
            deadline(&c),
            Some(Utc.with_ymd_and_hms(2026, 12, 2, 2, 1, 0).unwrap())
        );
    }

    #[test]
    fn cron_across_dst_gap_does_not_panic() {
        let s = parse_cron("30 2 * * *", "America/New_York", t(0, 0, 0)).unwrap();
        let tz = chrono_tz::America::New_York;
        let after = Utc.with_ymd_and_hms(2026, 3, 8, 6, 0, 0).unwrap();
        let next = next_expected(&s, after).unwrap();
        assert!(next > after);
        // 02:30 does not exist on 2026-03-08 in New York: expect the first valid
        // time after the gap (03:00 local) or the next day's 02:30.
        let local = next.with_timezone(&tz);
        assert!(
            (local.day() == 8 && local.hour() == 3) || (local.day() == 9 && local.hour() == 2),
            "got {local}"
        );
    }

    /// Fall-back: on 2026-10-25 Berlin goes 03:00 CEST -> 02:00 CET, so 02:30
    /// local happens twice (00:30Z and 01:30Z). Observed: croner picks the
    /// FIRST occurrence (00:30Z, CEST). The job still fires once per day, not
    /// twice: after the first occurrence the next one is the following day.
    #[test]
    fn cron_deadline_on_dst_fall_back() {
        let s = parse_cron("30 2 * * *", "Europe/Berlin", t(0, 0, 0)).unwrap();
        // The previous run was the day before: 2026-10-24 02:30 CEST = 00:30Z.
        let last = Utc.with_ymd_and_hms(2026, 10, 24, 0, 30, 0).unwrap();
        let first = next_expected(&s, last).unwrap();
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap());
        // After the first occurrence the ambiguous 01:30Z (02:30 CET) is not
        // used again; the next run is on the 26th at 02:30 CET = 01:30Z.
        let second = next_expected(&s, first).unwrap();
        assert_eq!(
            second,
            Utc.with_ymd_and_hms(2026, 10, 26, 1, 30, 0).unwrap()
        );
        // The deadline of a check pinged at the first occurrence is that
        // second run plus grace.
        let mut c = check(s, Status::Up);
        c.last_ping_at = Some(first);
        assert_eq!(
            deadline(&c),
            Some(Utc.with_ymd_and_hms(2026, 10, 26, 1, 31, 0).unwrap())
        );
    }

    /// Spring-forward: on 2026-03-29 Berlin goes 02:00 CET -> 03:00 CEST, so
    /// 02:30 local does not exist. Observed: croner shifts the run to the first
    /// valid instant after the gap, 03:00 CEST = 01:00Z. The day is not skipped
    /// (no false DOWN), but the expected time is 30 minutes earlier in UTC than
    /// a normal day's 01:30Z, so a job that really runs at 01:30Z relies on grace.
    #[test]
    fn cron_deadline_on_dst_spring_forward() {
        let s = parse_cron("30 2 * * *", "Europe/Berlin", t(0, 0, 0)).unwrap();
        // Previous run: 2026-03-28 02:30 CET = 01:30Z.
        let last = Utc.with_ymd_and_hms(2026, 3, 28, 1, 30, 0).unwrap();
        let next = next_expected(&s, last).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 3, 29, 1, 0, 0).unwrap());
    }

    #[test]
    fn next_expected_is_strictly_after() {
        let s = parse_cron("0 9 * * *", "UTC", t(0, 0, 0)).unwrap();
        let at_nine = Utc.with_ymd_and_hms(2026, 12, 2, 9, 0, 0).unwrap();
        let next = next_expected(&s, at_nine).unwrap();
        assert_eq!(next, at_nine + Duration::days(1));
    }

    /// An expression that parses but can never fire (30 February, 31 April)
    /// would give a check that is never scheduled and never alerts. Reject it
    /// when the check is created. A rare but real date (29 February) is fine.
    #[test]
    fn cron_that_never_fires_is_rejected() {
        for expr in ["0 0 30 2 *", "0 0 31 4 *"] {
            assert!(
                matches!(
                    parse_cron(expr, "UTC", t(0, 0, 0)),
                    Err(ScheduleError::InvalidCron(_))
                ),
                "{expr} was accepted"
            );
        }
        assert!(parse_cron("0 0 29 2 *", "UTC", t(0, 0, 0)).is_ok());
    }

    #[test]
    fn invalid_cron_and_tz_are_rejected() {
        assert!(matches!(
            parse_cron("not a cron", "UTC", t(0, 0, 0)),
            Err(ScheduleError::InvalidCron(_))
        ));
        assert!(matches!(
            parse_cron("* * * * * *", "UTC", t(0, 0, 0)),
            Err(ScheduleError::InvalidCron(_))
        ));
        assert!(matches!(
            parse_cron("* * * * *", "Mars/Base", t(0, 0, 0)),
            Err(ScheduleError::InvalidTimezone(_))
        ));
    }

    #[test]
    fn period_and_grace_limits() {
        assert!(validate_period(60).is_ok());
        assert!(validate_period(31_536_000).is_ok());
        assert!(validate_period(31_536_001).is_err());
        assert!(validate_grace(60).is_ok());
        assert!(validate_grace(31_536_001).is_err());
    }

    #[test]
    fn period_below_60_is_rejected() {
        for secs in [-1, 0, 1, 59] {
            let err = validate_period(secs).unwrap_err();
            assert!(err.to_string().contains("60"), "{err}");
        }
    }

    #[test]
    fn grace_below_60_is_rejected() {
        for secs in [-1, 0, 1, 59] {
            let err = validate_grace(secs).unwrap_err();
            assert!(err.to_string().contains("60"), "{err}");
        }
    }

    /// A `start` ping gives the run `grace` seconds to finish. With the
    /// smallest grace the deadline is still in the future, not already due.
    #[test]
    fn start_ping_with_minimum_grace_does_not_go_down_at_once() {
        let started = t(12, 0, 0);
        let mut c = Check::new_for_test(
            period_secs(MIN_PERIOD_SECS),
            Duration::seconds(MIN_GRACE_SECS),
            Status::New,
        );
        c.last_start_at = Some(started);
        assert_eq!(deadline(&c), Some(started + Duration::seconds(60)));
    }

    /// `compile_cron` accepts `0 0 30 2 *` (valid syntax) but evaluating it
    /// fails, which is exactly the case `deadline` must not swallow.
    #[test]
    fn cron_failure_falls_back_to_going_down() {
        use std::sync::atomic::Ordering::Relaxed;
        let s = compile_cron("0 0 30 2 *", "UTC").unwrap();
        assert!(next_expected(&s, t(12, 0, 0)).is_err());
        let mut c = check(s, Status::Up);
        c.last_ping_at = Some(t(12, 0, 0));
        // The counter is process-wide and tests run in parallel, so only
        // assert that it grew.
        let before = crate::common::metrics::SCHEDULE_ERRORS_TOTAL.load(Relaxed);
        assert_eq!(deadline(&c), Some(t(12, 1, 0)));
        assert!(crate::common::metrics::SCHEDULE_ERRORS_TOTAL.load(Relaxed) > before);
    }

    #[test]
    fn cron_is_parsed_once() {
        let s = compile_cron("*/5 * * * *", "UTC").unwrap();
        let mut at = t(12, 0, 0);
        for _ in 0..1000 {
            at = next_expected(&s, at).unwrap();
        }
        assert_eq!(at, t(12, 0, 0) + Duration::minutes(5 * 1000));
    }

    #[test]
    fn schedules_compare_by_expr_and_tz() {
        let a = compile_cron("0 9 * * *", "UTC").unwrap();
        assert_eq!(a, compile_cron("0 9 * * *", "UTC").unwrap());
        assert_ne!(a, compile_cron("0 10 * * *", "UTC").unwrap());
        assert_ne!(a, compile_cron("0 9 * * *", "Asia/Tokyo").unwrap());
        assert_ne!(a, period_secs(60));
    }
}
