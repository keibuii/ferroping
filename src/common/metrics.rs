//! Process metrics, exported in Prometheus text format at `/metrics`.
//!
//! Counters are plain `AtomicU64`s: incrementing one is a single CPU instruction,
//! cheap enough for the ping hot path, and needs no lock.
//!
//! Rust concepts shown here:
//! - Atomics (`AtomicU64`, `AtomicI64`) shared through `Arc` without a lock.
//! - A `Mutex<()>` guarding a *pair* of atomics: each atomic alone is
//!   race-free, but "update both or neither" needs a lock. It is only taken
//!   on cold paths, after a lock-free check filters out the common case.

use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};

use chrono::{DateTime, TimeDelta, Utc};

/// Impairments closer together than this belong to one episode. A quieter
/// gap ends the episode, and the next impairment starts a new one.
pub const EPISODE_GAP: TimeDelta = TimeDelta::minutes(5);

/// The current impairment episode: when it started and when it was last
/// seen. Both are the epoch if ferroping was never impaired.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Impairment {
    pub since: DateTime<Utc>,
    pub at: DateTime<Utc>,
}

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
    /// Body bytes of pings that were accepted but not yet taken off the
    /// writer queue. The ping handler adds, the writer subtracts.
    pub queued_bytes: AtomicUsize,
    /// True while the most recent write batch failed; drives `/readyz`.
    pub writer_failing: std::sync::atomic::AtomicBool,
    /// Sum of batch commit durations, in microseconds.
    pub writer_batch_micros_sum: AtomicU64,
    /// Longest time, in milliseconds, from a flip's own time to the commit
    /// that stored it, since start. Raised with `fetch_max`, never lowered.
    pub flip_commit_delay_max_ms: AtomicU64,
    /// Unix seconds of the last committed write batch (0 = none yet). Lets an
    /// alert catch a writer that is alive but stuck.
    pub writer_last_batch_secs: AtomicI64,
    pub notifications_sent_total: AtomicU64,
    /// Failed or rate-limited sends that were scheduled for another try.
    pub notifications_retried_total: AtomicU64,
    /// Notifications that failed permanently (after all retries).
    pub notifications_failed_total: AtomicU64,
    /// Check rows that could not be loaded at startup (a gauge, set once).
    pub checks_unreadable: AtomicU64,
    /// Failed merges of staged pings into `pings_main` (by the writer).
    pub merge_errors_total: AtomicU64,
    /// True while the most recent merge failed; cleared by the next success.
    pub merge_failing: std::sync::atomic::AtomicBool,
    /// Staged pings that replaced a stored ping with the same `(check, n)`.
    /// Zero on every normal path; non-zero after a hand edit or a restore.
    pub ping_number_conflicts_total: AtomicU64,
    /// Scrape-time queries that failed or timed out. Their series are left out
    /// of the exposition (never written as -1), and this counter says so.
    pub scrape_errors_total: AtomicU64,
    /// The latest moment (Unix milliseconds) at which ferroping itself could
    /// not observe pings: startup, a failing writer, a full ping queue, or a
    /// wall-clock jump. New DOWN flips are held around it (see
    /// `state::on_deadline`). 0 (the epoch) means "never".
    pub impaired_at_ms: AtomicI64,
    /// Start (Unix milliseconds) of the episode `impaired_at_ms` belongs to.
    /// It caps the hold, so endless impairments cannot suppress alerts.
    pub impaired_since_ms: AtomicI64,
    /// Serialises updates of the two fields above, and reads of the pair.
    impairment_lock: Mutex<()>,
}

impl Metrics {
    /// Give back `n` bytes of the queue budget. Saturates at 0 so a caller that
    /// never reserved (a test feeding the writer directly) cannot wrap the gauge.
    pub fn release_queued_bytes(&self, n: usize) {
        if n == 0 {
            return;
        }
        // A compare-exchange loop (not `fetch_update`, which newer toolchains
        // deprecate in favour of an API past our MSRV).
        let mut cur = self.queued_bytes.load(Ordering::Relaxed);
        while let Err(seen) = self.queued_bytes.compare_exchange_weak(
            cur,
            cur.saturating_sub(n),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            cur = seen;
        }
    }

    /// Record that ferroping was impaired at `at`. Keeps the latest time, so a
    /// late caller with an older timestamp cannot shorten a hold. Starts a new
    /// episode if the previous impairment is more than `EPISODE_GAP` ago.
    pub fn note_impaired(&self, at: DateTime<Utc>) {
        let ms = at.timestamp_millis();
        // Lock-free fast path: during a 503 storm most calls carry a time
        // already recorded (same millisecond), and must not queue on the lock.
        if ms <= self.impaired_at_ms.load(Ordering::Relaxed) {
            return;
        }
        // Two fields must change together, which one atomic cannot express
        // (a CAS loop over both would need them packed into one word). The
        // lock is held for two loads and two stores.
        let _guard = self.lock();
        let current = self.impaired_at_ms.load(Ordering::Relaxed);
        if ms <= current {
            return; // someone recorded a later time meanwhile
        }
        if ms - current > EPISODE_GAP.num_milliseconds() {
            self.impaired_since_ms.store(ms, Ordering::Relaxed);
        }
        self.impaired_at_ms.store(ms, Ordering::Relaxed);
    }

    /// Start a new episode at `at` regardless of the gap. Used when the server
    /// starts accepting: until then nobody could reach us at all, so the time
    /// spent building and binding must not count against the hold.
    pub fn start_episode(&self, at: DateTime<Utc>) {
        let ms = at.timestamp_millis();
        let _guard = self.lock();
        self.impaired_since_ms.store(ms, Ordering::Relaxed);
        self.impaired_at_ms.fetch_max(ms, Ordering::Relaxed);
    }

    /// The current episode, read consistently (both fields under the lock).
    pub fn impairment(&self) -> Impairment {
        let _guard = self.lock();
        Impairment {
            since: from_ms(self.impaired_since_ms.load(Ordering::Relaxed)),
            at: from_ms(self.impaired_at_ms.load(Ordering::Relaxed)),
        }
    }

    /// The last impairment time (the epoch if there was none).
    pub fn impaired_at(&self) -> DateTime<Utc> {
        from_ms(self.impaired_at_ms.load(Ordering::Relaxed))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        // The guarded data is `()`: a panic elsewhere cannot leave it broken,
        // so a poisoned lock is safe to reuse.
        self.impairment_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

fn from_ms(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

/// Index of a ping kind in `Metrics::pings_by_kind`.
pub fn kind_index(kind: crate::domain::model::PingKind) -> usize {
    use crate::domain::model::PingKind::*;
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

    #[test]
    fn new_episode_after_gap() {
        let m = Metrics::default();
        let t = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        m.note_impaired(t);
        let later = t + chrono::Duration::minutes(4);
        m.note_impaired(later); // within EPISODE_GAP: same episode
        assert_eq!(
            m.impairment(),
            Impairment {
                since: t,
                at: later
            }
        );
        let next = later + EPISODE_GAP + chrono::Duration::seconds(1);
        m.note_impaired(next); // after a quiet gap: a new episode
        assert_eq!(
            m.impairment(),
            Impairment {
                since: next,
                at: next
            }
        );
    }

    #[test]
    fn start_episode_resets_the_start() {
        let m = Metrics::default();
        let t = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        m.note_impaired(t);
        let listening = t + chrono::Duration::seconds(5);
        m.start_episode(listening);
        assert_eq!(
            m.impairment(),
            Impairment {
                since: listening,
                at: listening
            }
        );
    }
}
