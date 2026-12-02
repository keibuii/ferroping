//! Per-IP failure limiter for the two secrets a stranger can guess: the
//! dashboard password and the API key.
//!
//! After `max_failures` wrong guesses inside one `window`, the IP is locked out
//! for `lockout`. The lockout is checked *before* the secret is compared, so a
//! locked IP gets 429 even when it finally presents the right secret. A
//! successful login forgets the IP. The hot `/ping/…` path never touches this.
//!
//! The limiter is keyed by the address `client_ip` works out, so behind a proxy
//! `trusted_proxies` must be set; otherwise every client shares the proxy's IP.
//!
//! Rust concepts shown here:
//! - `DashMap`: a sharded concurrent map, so requests lock only their own shard.
//! - Time passed in as an argument (`now: Instant`): tests can move the clock
//!   without sleeping.
//! - Constant-time comparison of fixed-length hashes (`sha2` + `subtle`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use dashmap::DashMap;
use ipnet::IpNet;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::client_ip::client_ip;

/// Failures allowed per window before the lockout starts.
pub const MAX_FAILURES: u32 = 10;
/// The window in which failures are counted.
pub const WINDOW: Duration = Duration::from_secs(15 * 60);
/// How long a locked-out IP is refused.
pub const LOCKOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug)]
struct Entry {
    failures: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

#[derive(Debug)]
pub struct FailureLimiter {
    entries: DashMap<IpAddr, Entry>,
    max_failures: u32,
    window: Duration,
    lockout: Duration,
}

impl Default for FailureLimiter {
    fn default() -> Self {
        Self::new(MAX_FAILURES, WINDOW, LOCKOUT)
    }
}

impl FailureLimiter {
    pub fn new(max_failures: u32, window: Duration, lockout: Duration) -> Self {
        FailureLimiter {
            entries: DashMap::new(),
            max_failures,
            window,
            lockout,
        }
    }

    /// `Ok` if `ip` may try; otherwise how long until it may.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        match self.entries.get(&ip).and_then(|e| e.locked_until) {
            Some(until) if until > now => Err(until - now),
            _ => Ok(()),
        }
    }

    /// Record a wrong guess; the `max_failures`-th one starts the lockout.
    pub fn fail(&self, ip: IpAddr, now: Instant) {
        let mut e = self.entries.entry(ip).or_insert(Entry {
            failures: 0,
            window_start: now,
            locked_until: None,
        });
        let lock_over = e.locked_until.is_some_and(|u| u <= now);
        if lock_over || now.duration_since(e.window_start) >= self.window {
            e.failures = 0;
            e.window_start = now;
            e.locked_until = None;
        }
        e.failures += 1;
        if e.failures >= self.max_failures {
            e.locked_until = Some(now + self.lockout);
        }
    }

    /// A correct secret forgets the IP's failures.
    pub fn succeed(&self, ip: IpAddr) {
        self.entries.remove(&ip);
    }

    /// Drop entries that can no longer affect a decision (cheap; run per
    /// retention pass so the map cannot grow without bound).
    pub fn prune(&self, now: Instant) {
        self.entries.retain(|_, e| {
            let locked = e.locked_until.is_some_and(|u| u > now);
            locked || now.duration_since(e.window_start) < self.window
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The limiter key for a request. No address (Unix socket, no proxy header)
/// maps to one shared bucket, `0.0.0.0`.
pub fn limiter_key(peer: Option<SocketAddr>, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    client_ip(peer, headers, trusted).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Compare two secrets without leaking their length or matching prefix:
/// hash both to 32 bytes first, then compare those in constant time.
pub fn secrets_match(given: &str, expected: &str) -> bool {
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    a.ct_eq(&b).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));

    fn limiter() -> FailureLimiter {
        FailureLimiter::new(3, Duration::from_secs(60), Duration::from_secs(120))
    }

    #[test]
    fn locks_after_max_failures() {
        let l = limiter();
        let t = Instant::now();
        l.fail(IP, t);
        l.fail(IP, t);
        assert!(l.check(IP, t).is_ok());
        l.fail(IP, t);
        assert_eq!(l.check(IP, t), Err(Duration::from_secs(120)));
        // Another address is unaffected.
        assert!(
            l.check(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 8)), t)
                .is_ok()
        );
    }

    #[test]
    fn success_resets() {
        let l = limiter();
        let t = Instant::now();
        l.fail(IP, t);
        l.fail(IP, t);
        l.succeed(IP);
        l.fail(IP, t);
        l.fail(IP, t);
        assert!(l.check(IP, t).is_ok());
    }

    #[test]
    fn lock_expires() {
        let l = limiter();
        let t = Instant::now();
        for _ in 0..3 {
            l.fail(IP, t);
        }
        assert!(l.check(IP, t + Duration::from_secs(119)).is_err());
        let later = t + Duration::from_secs(120);
        assert!(l.check(IP, later).is_ok());
        // The count starts over: one more failure does not re-lock.
        l.fail(IP, later);
        assert!(l.check(IP, later).is_ok());
    }

    #[test]
    fn old_failures_age_out_of_the_window() {
        let l = limiter();
        let t = Instant::now();
        l.fail(IP, t);
        l.fail(IP, t);
        l.fail(IP, t + Duration::from_secs(61));
        assert!(l.check(IP, t + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn prune_drops_idle_entries() {
        let l = limiter();
        let t = Instant::now();
        l.fail(IP, t);
        l.prune(t + Duration::from_secs(30));
        assert_eq!(l.len(), 1, "still inside its window");
        l.prune(t + Duration::from_secs(61));
        assert_eq!(l.len(), 0);
        for _ in 0..3 {
            l.fail(IP, t);
        }
        l.prune(t + Duration::from_secs(61));
        assert_eq!(l.len(), 1, "a locked entry is kept");
        l.prune(t + Duration::from_secs(121));
        assert_eq!(l.len(), 0);
    }

    #[test]
    fn secrets_match_compares_content() {
        assert!(secrets_match("abc", "abc"));
        assert!(!secrets_match("abc", "abcd"));
        assert!(!secrets_match("", "abc"));
    }

    #[test]
    fn no_address_shares_one_bucket() {
        let k = limiter_key(None, &HeaderMap::new(), &[]);
        assert_eq!(k, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    }
}
