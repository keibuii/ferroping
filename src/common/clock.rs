//! Time source abstraction.
//!
//! Code never reads the wall clock directly; it asks a `Clock`. Production uses
//! `SystemClock`; tests use `TokioClock`, which follows tokio's (pausable) time so
//! a test can jump forward an hour instantly with `tokio::time::advance`.
//!
//! Every clock returns whole milliseconds: the database stores times in
//! milliseconds, so a finer in-memory time would show one value while the
//! process runs and another after a restart reloads it.
//!
//! Rust concepts shown here: traits, trait objects (`Arc<dyn Clock>`), and the
//! `Send + Sync + 'static` bounds needed to share a value across async tasks.

use chrono::{DateTime, SubsecRound, Utc};

/// `t` cut down to whole milliseconds (rounded down, so time never runs ahead).
pub fn to_millis(t: DateTime<Utc>) -> DateTime<Utc> {
    t.trunc_subsecs(3)
}

/// Something that can tell the current time.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> DateTime<Utc>;
}

/// The real wall clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        to_millis(Utc::now())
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
        to_millis(self.base_utc + chrono::Duration::from_std(elapsed).unwrap_or_default())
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
    use chrono::{TimeZone, Timelike};

    #[test]
    fn clocks_return_whole_milliseconds() {
        assert_eq!(SystemClock.now().nanosecond() % 1_000_000, 0);
        let t = chrono::Utc
            .with_ymd_and_hms(2026, 12, 2, 12, 0, 0)
            .unwrap()
            .with_nanosecond(123_456_789)
            .unwrap();
        assert_eq!(to_millis(t).nanosecond(), 123_000_000);
    }

    #[tokio::test(start_paused = true)]
    async fn tokio_clock_rounds_to_milliseconds() {
        let clock = TokioClock::new(chrono::Utc::now());
        tokio::time::advance(std::time::Duration::from_micros(1_500)).await;
        assert_eq!(clock.now().nanosecond() % 1_000_000, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn tokio_clock_follows_paused_time() {
        let t0 = chrono::Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();
        let clock = TokioClock::new(t0);
        tokio::time::advance(std::time::Duration::from_secs(90)).await;
        assert_eq!(clock.now(), t0 + chrono::Duration::seconds(90));
    }

    /// Only `clock.rs` may read the wall clock (`SystemClock`). Everything else
    /// asks a `Clock`, so tests can control time. `Instant::now()` is fine: it is
    /// monotonic, not a timestamp. Code after a `#[cfg(test)] mod` is skipped.
    #[test]
    fn no_wall_clock_outside_clock_rs() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        let banned = ["Utc::now(", "Local::now(", "SystemTime::now("];
        let mut found = Vec::new();
        for f in files {
            let name = f.file_name().unwrap();
            if name == "clock.rs" || name == "tests.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                // Stop at the test module; test code may read the wall clock.
                if line.trim() == "#[cfg(test)]"
                    && lines.get(i + 1).is_some_and(|n| n.starts_with("mod "))
                {
                    break;
                }
                if banned.iter().any(|b| line.contains(b)) {
                    found.push(format!("{}:{}: {}", f.display(), i + 1, line.trim()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "wall-clock reads outside clock.rs:\n{}",
            found.join("\n")
        );
    }

    /// Docs rule from CLAUDE.md: every module starts with a `//!` doc that lists
    /// its "Rust concepts shown here". `tests.rs` files are exempt (they are
    /// test code, not modules a reader studies). Lives beside the scanner above
    /// because both walk `src/` the same way.
    #[test]
    fn every_module_lists_rust_concepts() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        let mut bad = Vec::new();
        for f in files {
            if f.file_name().unwrap() == "tests.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            // Only the leading `//!` block counts: the marker elsewhere in the file
            // (a string, a later comment) must not satisfy the check.
            let header: String = text
                .lines()
                .take_while(|l| l.starts_with("//!"))
                .collect::<Vec<_>>()
                .join("\n");
            if !header.contains("Rust concepts shown here") {
                bad.push(f.display().to_string());
            }
        }
        bad.sort();
        assert!(
            bad.is_empty(),
            "modules without a `//!` doc listing \"Rust concepts shown here\":\n{}",
            bad.join("\n")
        );
    }
}
