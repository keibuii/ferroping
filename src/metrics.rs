//! Process metrics, exported in Prometheus text format at `/metrics`.
//!
//! Counters are plain `AtomicU64`s: incrementing one is a single CPU instruction,
//! cheap enough for the ping hot path, and needs no lock.
//!
//! Rust concepts shown here:
//! - Atomics (`AtomicU64`, `AtomicI64`) shared through `Arc` without a lock.
//! - `fetch_max`: an atomic "keep the larger value", so concurrent writers can
//!   never move a timestamp backwards.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use chrono::{DateTime, Utc};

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
    /// The latest moment (Unix milliseconds) at which ferroping itself could
    /// not observe pings: startup, a failing writer, a full ping queue, or a
    /// wall-clock jump. New DOWN flips are held until one grace period after
    /// it (see `state::on_deadline`). 0 (the epoch) means "never".
    pub impaired_at_ms: AtomicI64,
}

impl Metrics {
    /// Record that ferroping was impaired at `at`. Keeps the latest time, so a
    /// late caller with an older timestamp cannot shorten a hold.
    pub fn note_impaired(&self, at: DateTime<Utc>) {
        self.impaired_at_ms
            .fetch_max(at.timestamp_millis(), Ordering::Relaxed);
    }

    /// The last impairment time (the epoch if there was none).
    pub fn impaired_at(&self) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(self.impaired_at_ms.load(Ordering::Relaxed))
            .unwrap_or_default()
    }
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

    #[test]
    fn note_impaired_keeps_the_latest_time() {
        let m = Metrics::default();
        assert_eq!(m.impaired_at(), DateTime::<Utc>::default());
        let t = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        m.note_impaired(t);
        m.note_impaired(t - chrono::Duration::seconds(5));
        assert_eq!(m.impaired_at(), t);
    }
}
