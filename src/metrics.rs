//! Process metrics, exported in Prometheus text format at `/metrics`.
//!
//! Counters are plain `AtomicU64`s: incrementing one is a single CPU instruction,
//! cheap enough for the ping hot path, and needs no lock.

use std::sync::atomic::{AtomicU64, Ordering};

/// All counters of one ferroping process.
#[derive(Debug, Default)]
pub struct Metrics {
    pub writer_batches_total: AtomicU64,
    pub writer_events_total: AtomicU64,
    pub writer_errors_total: AtomicU64,
    /// Sum of batch commit durations, in microseconds.
    pub writer_batch_micros_sum: AtomicU64,
}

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
