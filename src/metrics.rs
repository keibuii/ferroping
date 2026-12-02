//! Process metrics, exported in Prometheus text format at `/metrics`.
//!
//! Counters are plain `AtomicU64`s: incrementing one is a single CPU instruction,
//! cheap enough for the ping hot path, and needs no lock.

use std::sync::atomic::{AtomicU64, Ordering};

/// Cron evaluations that failed at runtime. A process-wide static because
/// `schedule::deadline` is a pure function with no `Metrics` handle.
pub static SCHEDULE_ERRORS_TOTAL: AtomicU64 = AtomicU64::new(0);

/// All counters of one ferroping process.
#[derive(Debug, Default)]
pub struct Metrics {
    /// Accepted pings, indexed by `kind_index`.
    pub pings_by_kind: [AtomicU64; 5],
    pub pings_unknown_total: AtomicU64,
    pub pings_rejected_total: AtomicU64,
    pub writer_batches_total: AtomicU64,
    pub writer_events_total: AtomicU64,
    pub writer_errors_total: AtomicU64,
    /// True while the most recent write batch failed; drives `/healthz`.
    pub writer_failing: std::sync::atomic::AtomicBool,
    /// Sum of batch commit durations, in microseconds.
    pub writer_batch_micros_sum: AtomicU64,
    pub notifications_sent_total: AtomicU64,
    /// Notifications that failed permanently (after all retries).
    pub notifications_failed_total: AtomicU64,
    /// Check rows that could not be loaded at startup (a gauge, set once).
    pub checks_unreadable: AtomicU64,
    /// Failed merges of staged pings into `pings_main` (writer and retention).
    pub merge_errors_total: AtomicU64,
    /// True while the most recent merge failed; cleared by the next success.
    pub merge_failing: std::sync::atomic::AtomicBool,
}

/// Index of a ping kind in `Metrics::pings_by_kind`.
pub fn kind_index(kind: crate::model::PingKind) -> usize {
    use crate::model::PingKind::*;
    match kind {
        Success => 0,
        Start => 1,
        Fail => 2,
        Log => 3,
        ExitCode(_) => 4,
    }
}

/// Label values matching `kind_index`.
pub const KIND_LABELS: [&str; 5] = ["success", "start", "fail", "log", "exit_code"];

/// Increment a counter by `n`.
pub fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_increments() {
        let m = Metrics::default();
        add(&m.writer_events_total, 3);
        assert_eq!(m.writer_events_total.load(Ordering::Relaxed), 3);
    }
}
