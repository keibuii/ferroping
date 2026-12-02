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

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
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
/// Most keys tracked at once, so a flood of distinct sources cannot grow the
/// map without bound (100k entries is a few MB).
pub const MAX_TRACKED: usize = 100_000;

#[derive(Debug)]
struct Entry {
    failures: u32,
    window_start: Instant,
    locked_until: Option<Instant>,
}

impl Entry {
    fn new(now: Instant) -> Self {
        Entry {
            failures: 0,
            window_start: now,
            locked_until: None,
        }
    }

    /// Count one failure, first restarting an expired window or lockout.
    fn record(&mut self, now: Instant, window: Duration, max: u32, lockout: Duration) {
        let lock_over = self.locked_until.is_some_and(|u| u <= now);
        if lock_over || now.duration_since(self.window_start) >= window {
            *self = Entry::new(now);
        }
        self.failures += 1;
        if self.failures >= max {
            self.locked_until = Some(now + lockout);
        }
    }

    fn expired(&self, now: Instant, window: Duration) -> bool {
        let locked = self.locked_until.is_some_and(|u| u > now);
        !locked && now.duration_since(self.window_start) >= window
    }
}

/// The window is fixed, not sliding: it starts at a key's first failure and
/// the count resets once it has elapsed. Worst case, an attacker gets
/// `2 * max_failures - 1` guesses by straddling a boundary (the bursts land
/// on either side of it), which is still a tiny number.
///
/// Memory is bounded by `max_tracked`. Trade-off: when the map is full of
/// live entries, failures of *new* keys share one overflow bucket. A flood
/// from many sources then locks out new IPs (fail closed) rather than
/// exhausting memory; IPs already tracked are unaffected.
#[derive(Debug)]
pub struct FailureLimiter {
    entries: DashMap<IpAddr, Entry>,
    /// Shared bucket for new keys while the map is full. A separate field, not
    /// a map key, so no client address (`::1` and all of `::/64` are valid
    /// keys) can ever land in it by accident.
    overflow: Mutex<Option<Entry>>,
    max_tracked: usize,
    max_failures: u32,
    window: Duration,
    lockout: Duration,
}

impl Default for FailureLimiter {
    fn default() -> Self {
        Self::new(MAX_FAILURES, WINDOW, LOCKOUT, MAX_TRACKED)
    }
}

impl FailureLimiter {
    pub fn new(max_failures: u32, window: Duration, lockout: Duration, max_tracked: usize) -> Self {
        FailureLimiter {
            entries: DashMap::new(),
            overflow: Mutex::new(None),
            max_tracked,
            max_failures,
            window,
            lockout,
        }
    }

    /// `Ok` if `ip` may try; otherwise how long until it may.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        // A tracked key answers for itself; an untracked one is judged by the
        // overflow bucket (locked only while a flood fills the map).
        let locked_until = match self.entries.get(&ip) {
            Some(e) => e.locked_until,
            None => self
                .overflow
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|e| e.locked_until),
        };
        match locked_until {
            Some(until) if until > now => Err(until - now),
            _ => Ok(()),
        }
    }

    /// Record a wrong guess; the `max_failures`-th one starts the lockout.
    pub fn fail(&self, ip: IpAddr, now: Instant) {
        if self.entries.len() >= self.max_tracked && !self.entries.contains_key(&ip) {
            // Full: free what has expired, and if that is not enough, count
            // this failure in the shared overflow bucket instead of inserting.
            self.prune(now);
            if self.entries.len() >= self.max_tracked {
                self.overflow
                    .lock()
                    .unwrap()
                    .get_or_insert_with(|| Entry::new(now))
                    .record(now, self.window, self.max_failures, self.lockout);
                return;
            }
        }
        self.entries
            .entry(ip)
            .or_insert_with(|| Entry::new(now))
            .record(now, self.window, self.max_failures, self.lockout);
    }

    /// A correct secret forgets the IP's failures.
    pub fn succeed(&self, ip: IpAddr) {
        self.entries.remove(&ip);
    }

    /// Drop entries that can no longer affect a decision (cheap; run per
    /// retention pass so the map cannot grow without bound).
    pub fn prune(&self, now: Instant) {
        self.entries.retain(|_, e| !e.expired(now, self.window));
        let mut overflow = self.overflow.lock().unwrap();
        if overflow
            .as_ref()
            .is_some_and(|e| e.expired(now, self.window))
        {
            *overflow = None;
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// The limiter key for a request. No address (Unix socket, no proxy header)
/// maps to one shared bucket, `0.0.0.0`. IPv4-mapped IPv6 counts as that IPv4,
/// and other IPv6 addresses are keyed by their /64: one host owns a whole /64,
/// so per-address keys would let it rotate sources and never hit the limit.
pub fn limiter_key(peer: Option<SocketAddr>, headers: &HeaderMap, trusted: &[IpNet]) -> IpAddr {
    match client_ip(peer, headers, trusted) {
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        Some(IpAddr::V4(v4)) => IpAddr::V4(v4),
        Some(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !0u128 << 64)),
        },
    }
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
        FailureLimiter::new(3, Duration::from_secs(60), Duration::from_secs(120), 1000)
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

    fn key(ip: &str) -> IpAddr {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", ip.parse().unwrap());
        let trusted: Vec<IpNet> = vec!["127.0.0.1/32".parse().unwrap()];
        let peer = Some("127.0.0.1:1".parse().unwrap());
        limiter_key(peer, &h, &trusted)
    }

    #[test]
    fn ipv6_is_keyed_by_slash_64_and_mapped_v4_by_its_v4() {
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:203.0.113.7"), key("203.0.113.7"));
    }

    #[test]
    fn full_map_sends_new_keys_to_a_shared_overflow_bucket() {
        let l = FailureLimiter::new(3, Duration::from_secs(60), Duration::from_secs(120), 2);
        let t = Instant::now();
        let (a, b) = (IP, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 8)));
        l.fail(a, t);
        l.fail(b, t);
        // The map is full of live entries: new IPs share the overflow bucket.
        let (c, d) = (
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
            IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)),
        );
        l.fail(c, t);
        l.fail(d, t);
        l.fail(c, t);
        assert_eq!(l.len(), 2, "overflow is not a map entry");
        // Overflow is locked: an unseen IP is refused, tracked ones are not.
        assert!(l.check(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)), t).is_err());
        assert!(l.check(a, t).is_ok());
        assert!(l.check(b, t).is_ok());
        // Once entries expire, new keys are tracked normally again.
        let later = t + Duration::from_secs(121);
        assert!(
            l.check(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)), later)
                .is_ok()
        );
        l.fail(c, later);
        assert!(l.check(c, later).is_ok());
    }

    #[test]
    fn loopback_failures_do_not_lock_the_overflow_bucket() {
        let l = limiter();
        let t = Instant::now();
        let lo = key("::1");
        for _ in 0..3 {
            l.fail(lo, t);
        }
        assert!(l.check(lo, t).is_err());
        assert!(l.check(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)), t).is_ok());
    }
}
