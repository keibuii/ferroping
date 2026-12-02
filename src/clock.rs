//! Time source abstraction.
//!
//! Code never calls `Utc::now()` directly; it asks a `Clock`. Production uses
//! `SystemClock`; tests use `TokioClock`, which follows tokio's (pausable) time so
//! a test can jump forward an hour instantly with `tokio::time::advance`.
//!
//! Rust concepts shown here: traits, trait objects (`Arc<dyn Clock>`), and the
//! `Send + Sync + 'static` bounds needed to share a value across async tasks.

use chrono::{DateTime, Utc};

/// Something that can tell the current time.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> DateTime<Utc>;
}

/// The real wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock anchored at `start` that advances with `tokio::time::Instant`.
#[derive(Debug, Clone, Copy)]
pub struct TokioClock {
    base_utc: DateTime<Utc>,
    base_instant: tokio::time::Instant,
}

impl TokioClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        TokioClock {
            base_utc: start,
            base_instant: tokio::time::Instant::now(),
        }
    }
}

impl Clock for TokioClock {
    fn now(&self) -> DateTime<Utc> {
        let elapsed = tokio::time::Instant::now() - self.base_instant;
        self.base_utc + chrono::Duration::from_std(elapsed).unwrap_or_default()
    }
}

/// A `TokioClock` whose wall time can also jump without tokio time moving,
/// like an NTP step or a VM resumed after a pause. Test-only.
#[cfg(test)]
#[derive(Debug)]
pub struct JumpClock {
    inner: TokioClock,
    offset_ms: std::sync::atomic::AtomicI64,
}

#[cfg(test)]
impl JumpClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        JumpClock {
            inner: TokioClock::new(start),
            offset_ms: std::sync::atomic::AtomicI64::new(0),
        }
    }

    /// Move the wall clock forward by `by`, leaving tokio time alone.
    pub fn jump(&self, by: chrono::Duration) {
        self.offset_ms
            .fetch_add(by.num_milliseconds(), std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
impl Clock for JumpClock {
    fn now(&self) -> DateTime<Utc> {
        let offset = self.offset_ms.load(std::sync::atomic::Ordering::Relaxed);
        self.inner.now() + chrono::Duration::milliseconds(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[tokio::test(start_paused = true)]
    async fn tokio_clock_follows_paused_time() {
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();
        let clock = TokioClock::new(t0);
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        assert_eq!(clock.now(), t0 + chrono::Duration::seconds(90));
    }
}
