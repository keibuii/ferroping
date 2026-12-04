//! Check state transitions and the in-memory registry.
//!
//! The rules ("a fail ping makes a check down", "a missed deadline makes it down"…)
//! are plain functions that take `&mut Check` — easy to test, no locking.
//! `Registry` wraps them for concurrent use.
//!
//! Rust concepts shown here:
//! - `&mut` borrows: `on_ping` may change the check it is given, and the compiler
//!   guarantees nobody else touches it at the same time.
//! - `DashMap`: a concurrent hash map split into shards, each with its own lock.
//!   Thousands of ping requests can update different checks in parallel without
//!   one global `Mutex` becoming the bottleneck.
//! - Closures (`update_config(id, |c| ...)`) to run code while holding a lock.
//! - A second index (`ping_index`) kept in step with the main map, so a ping
//!   can find its check by the secret key while everything else uses the id.
//! - Visiting by reference (`for_each(|c: &Check| ...)`) instead of returning
//!   copies: periodic tasks read every check without cloning any of them.
//! - A bounded `BinaryHeap` to pick the smallest `limit` keys out of n in
//!   O(n log limit), so a page is selected without sorting everything.
//! - A `static AtomicU64`: one counter shared by every thread without a lock;
//!   `fetch_add` hands out each value exactly once.

use std::collections::BinaryHeap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use dashmap::DashMap;

use crate::common::metrics::Impairment;
use crate::domain::model::{Check, CheckId, Flip, PingKey, PingKind, Status};
use crate::domain::schedule::{deadline, is_running};

/// A ping as received by the HTTP layer, before it has a timestamp.
///
/// It has no `at` on purpose: the time must be read under the check's lock
/// (see `Registry::apply_ping_then`), so the caller cannot supply one, and
/// there is no placeholder value that could be read by mistake.
#[derive(Debug, Clone)]
pub struct PingRequest {
    pub kind: PingKind,
    pub rid: Option<String>,
    pub method: String,
    pub remote_addr: Option<IpAddr>,
    pub user_agent: Option<String>,
    pub body: String,
}

impl PingRequest {
    /// Stamp the request with its time. The fields are moved, not cloned, so
    /// the hot path allocates nothing here.
    fn at(self, at: DateTime<Utc>) -> PingInput {
        PingInput {
            kind: self.kind,
            rid: self.rid,
            at,
            method: self.method,
            remote_addr: self.remote_addr,
            user_agent: self.user_agent,
            body: self.body,
        }
    }
}

/// A timestamped ping, as `on_ping` consumes it.
#[derive(Debug, Clone)]
pub(crate) struct PingInput {
    pub kind: PingKind,
    pub rid: Option<String>,
    pub at: DateTime<Utc>,
    pub method: String,
    pub remote_addr: Option<IpAddr>,
    pub user_agent: Option<String>,
    pub body: String,
}

/// A ping as it will be stored.
#[derive(Debug, Clone, PartialEq)]
pub struct PingRecord {
    pub check_id: CheckId,
    /// The check's ping number: its `n_pings` right after this ping was applied.
    /// Strictly increasing per check; the database keys history by it.
    pub n: i64,
    pub kind: PingKind,
    pub rid: Option<String>,
    pub at: DateTime<Utc>,
    pub method: String,
    pub remote_addr: Option<String>,
    pub user_agent: Option<String>,
    pub body: String,
    pub duration_ms: Option<i64>,
}

/// The runtime columns of a check, copied out so the writer can persist them
/// without holding any lock.
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeSnapshot {
    pub check_id: CheckId,
    pub status: Status,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub last_start_at: Option<DateTime<Utc>>,
    pub last_start_rid: Option<String>,
    pub last_duration_ms: Option<i64>,
    pub n_pings: i64,
}

impl From<&Check> for RuntimeSnapshot {
    fn from(c: &Check) -> Self {
        RuntimeSnapshot {
            check_id: c.id,
            status: c.status,
            last_ping_at: c.last_ping_at,
            last_start_at: c.last_start_at,
            last_start_rid: c.last_start_rid.clone(),
            last_duration_ms: c.last_duration_ms,
            n_pings: c.n_pings,
        }
    }
}

/// Everything that follows from one ping.
#[derive(Debug, Clone)]
pub struct PingOutcome {
    pub record: PingRecord,
    pub snapshot: RuntimeSnapshot,
    pub flip: Option<Flip>,
    /// `Some(deadline)` when the deadline was created or may have moved earlier,
    /// so the scheduler must be told. Later deadlines are found lazily.
    pub reschedule: Option<DateTime<Utc>>,
}

/// Hands out `Check::flip_mark` values. A process-wide counter rather than a
/// per-check one: a check rebuilt from the database starts again at 0, and a
/// per-check count could then climb back to a value retention already saw.
static FLIP_MARKS: AtomicU64 = AtomicU64::new(0);

fn transition(check: &mut Check, to: Status, at: DateTime<Utc>, reason: String) -> Option<Flip> {
    if check.status == to {
        return None;
    }
    // Every flip goes through here, so this is the one place to stamp it.
    // `Relaxed`: only uniqueness matters, not ordering with other memory.
    check.flip_mark = FLIP_MARKS.fetch_add(1, Ordering::Relaxed) + 1;
    let flip = Flip {
        check_id: check.id,
        from: check.status,
        to,
        at,
        reason,
    };
    check.status = to;
    Some(flip)
}

fn reason_for(kind: PingKind) -> String {
    match kind {
        PingKind::ExitCode(c) => format!("ping: exit code {c}"),
        other => format!("ping: {}", other.as_str()),
    }
}

/// Apply one ping to a check.
pub(crate) fn on_ping(check: &mut Check, input: PingInput) -> PingOutcome {
    check.n_pings += 1;
    let mut duration_ms = None;
    let mut flip = None;
    let mut reschedule = None;

    match input.kind {
        PingKind::Log => {}
        PingKind::Start => {
            check.last_start_at = Some(input.at);
            check.last_start_rid = input.rid.clone();
            if check.status == Status::Paused {
                flip = transition(check, Status::New, input.at, reason_for(input.kind));
            }
            reschedule = deadline(check);
        }
        kind => {
            // A completion: success, fail or exit code.
            if is_running(check) && check.last_start_rid == input.rid {
                if let Some(start) = check.last_start_at {
                    let ms = (input.at - start).num_milliseconds().max(0);
                    duration_ms = Some(ms);
                    check.last_duration_ms = Some(ms);
                }
                check.last_start_at = None;
                check.last_start_rid = None;
            }
            check.last_ping_at = Some(input.at);
            let was_up = check.status == Status::Up;
            let target = if kind.is_failure() {
                Status::Down
            } else {
                Status::Up
            };
            flip = transition(check, target, input.at, reason_for(kind));
            if target == Status::Up && !was_up {
                reschedule = deadline(check);
            }
        }
    }

    let record = PingRecord {
        check_id: check.id,
        n: check.n_pings,
        kind: input.kind,
        rid: input.rid,
        at: input.at,
        method: input.method,
        remote_addr: input.remote_addr.map(|ip| ip.to_string()),
        user_agent: input.user_agent,
        body: input.body,
        duration_ms,
    };
    PingOutcome {
        record,
        snapshot: RuntimeSnapshot::from(&*check),
        flip,
        reschedule,
    }
}

/// Mark the check down if its deadline has passed. Returns the flip, if any.
///
/// `impaired` is the current episode in which ferroping itself could not see
/// pings (startup, failing writer, full queue, wall-clock jump). The flip is
/// held back until `hold_end`: the job may have pinged into the void, and a
/// false DOWN storm is worse than a slightly late real alert. A check already
/// Down has no deadline, so a restart never alerts for it again.
pub fn on_deadline(check: &mut Check, now: DateTime<Utc>, impaired: Impairment) -> Option<Flip> {
    let due = deadline(check)?;
    if now < due || now < hold_end(due, check.grace, impaired) {
        return None;
    }
    let reason = if is_running(check) {
        "run did not complete"
    } else {
        "deadline missed"
    };
    transition(check, Status::Down, now, reason.to_string())
}

/// When a flip that came due at `due` may happen, given an impairment
/// episode: one grace after the last impairment, but never later than one
/// grace after max(due, episode start). The second bound keeps the promise
/// "at most one grace late" even if impairments never stop (say, a job that
/// keeps hitting a full queue). With no impairment (the epoch) it is `due`
/// or earlier, so nothing is held.
fn hold_end(due: DateTime<Utc>, grace: chrono::Duration, impaired: Impairment) -> DateTime<Utc> {
    (impaired.at + grace).min(due.max(impaired.since) + grace)
}

/// Suspend monitoring until the next ping.
pub fn pause(check: &mut Check, now: DateTime<Utc>) -> Option<Flip> {
    transition(check, Status::Paused, now, "paused".to_string())
}

/// Which checks a listing shows. `None` fields match everything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListFilter {
    pub status: Option<Status>,
    /// Exact tag.
    pub tag: Option<String>,
    /// Case-insensitive substring of the name or of any tag.
    pub q: Option<String>,
}

impl ListFilter {
    /// `q_lower` is `self.q` lowercased once by the caller, not once per check.
    fn matches(&self, c: &Check, q_lower: Option<&str>) -> bool {
        if self.status.is_some_and(|s| s != c.status) {
            return false;
        }
        if let Some(tag) = &self.tag
            && !c.tags.iter().any(|t| t == tag)
        {
            return false;
        }
        match q_lower {
            None => true,
            Some(q) => {
                c.name.to_lowercase().contains(q)
                    || c.tags.iter().any(|t| t.to_lowercase().contains(q))
            }
        }
    }
}

/// The order of every listing: lowercase name, then id to break ties. The
/// same pair, taken from the last row, is the cursor for the next page.
pub type ListKey = (String, CheckId);

/// All checks, in memory, safe to use from many tasks at once.
#[derive(Debug, Default)]
pub struct Registry {
    checks: DashMap<CheckId, Check>,
    /// Ping key -> public id. Pings arrive with the key; every other code path
    /// (writer, scheduler, API) works with the id. This lookup
    /// replaces the old "does the check exist" test on the hot path, so a ping
    /// does the same number of map lookups as before, and the rest of the code
    /// stays unaware of the secret.
    ping_index: DashMap<PingKey, CheckId>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, check: Check) {
        let (id, key) = (check.id, check.ping_key);
        // Replacing a check whose key changed must not leave the old key behind.
        if let Some(old) = self.checks.insert(id, check)
            && old.ping_key != key
        {
            self.ping_index.remove(&old.ping_key);
        }
        self.ping_index.insert(key, id);
    }

    pub fn remove(&self, id: &CheckId) -> Option<Check> {
        let (_, check) = self.checks.remove(id)?;
        self.ping_index.remove(&check.ping_key);
        Some(check)
    }

    /// The check a ping key belongs to (the hot path's first lookup).
    pub fn id_for_ping_key(&self, key: &PingKey) -> Option<CheckId> {
        self.ping_index.get(key).map(|id| *id)
    }

    pub fn get(&self, id: &CheckId) -> Option<Check> {
        self.checks.get(id).map(|c| c.clone())
    }

    pub fn contains(&self, id: &CheckId) -> bool {
        self.checks.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.checks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    /// A copy of every check. O(n) clones: only for one-off work such as
    /// startup; periodic tasks use `for_each` and listings use `page`.
    pub fn list(&self) -> Vec<Check> {
        self.checks.iter().map(|c| c.value().clone()).collect()
    }

    /// Call `f` on every check by reference, without cloning. Each shard's
    /// read lock is held while `f` runs on its checks, so `f` must be quick
    /// and must not call back into the registry to change a check (that
    /// would wait on the lock this loop holds).
    pub fn for_each(&self, mut f: impl FnMut(&Check)) {
        for entry in self.checks.iter() {
            f(entry.value());
        }
    }

    /// Up to `limit` checks matching `filter` whose key comes after `after`,
    /// in `ListKey` order, each with the key it was selected by. Reading
    /// every check is O(n), but only small keys are kept while scanning, and
    /// only the returned page is cloned.
    ///
    /// The page is read in two steps (keys, then copies). A check renamed in
    /// between is returned with its new name but under its old key, and a
    /// check deleted in between is left out. Callers build the next cursor
    /// from the returned key, never from the copy, so a rename cannot make
    /// the next page skip or repeat rows.
    pub fn page(
        &self,
        filter: &ListFilter,
        after: Option<ListKey>,
        limit: usize,
    ) -> Vec<(ListKey, Check)> {
        if limit == 0 {
            return Vec::new();
        }
        let q_lower = filter.q.as_deref().map(str::to_lowercase);
        // A max-heap holding the `limit` smallest keys seen so far: its top
        // is the largest of them, the first one to drop for a smaller key.
        let mut best: BinaryHeap<ListKey> = BinaryHeap::with_capacity(limit + 1);
        self.for_each(|c| {
            if !filter.matches(c, q_lower.as_deref()) {
                return;
            }
            let key = (c.name.to_lowercase(), c.id);
            if after.as_ref().is_some_and(|a| key <= *a) {
                return;
            }
            if best.len() < limit {
                best.push(key);
            } else if best.peek().is_some_and(|top| key < *top) {
                best.pop();
                best.push(key);
            }
        });
        // Ascending order; the keys are already computed, so no key is
        // rebuilt during this sort.
        best.into_sorted_vec()
            .into_iter()
            .filter_map(|key| {
                let check = self.get(&key.1)?;
                Some((key, check))
            })
            .collect()
    }

    /// How many checks match `filter`, without cloning any.
    pub fn count(&self, filter: &ListFilter) -> usize {
        let q_lower = filter.q.as_deref().map(str::to_lowercase);
        let mut n = 0;
        self.for_each(|c| {
            if filter.matches(c, q_lower.as_deref()) {
                n += 1;
            }
        });
        n
    }

    // State changes come in two forms. The `_then` form runs a closure while
    // the check's lock is still held: callers use it to queue the matching
    // `WriteEvent` (with a writer slot reserved beforehand), so events for one
    // check reach the writer in exactly the order they happened in memory.

    /// `now` is called only after the check's lock is taken, and its result
    /// becomes the ping's time. Why: two pings to one check that race for the lock
    /// would otherwise be applied in the opposite order of their timestamps
    /// (the clock was read before waiting), and `last_ping_at` could go back.
    pub fn apply_ping_then<R>(
        &self,
        id: &CheckId,
        request: PingRequest,
        now: impl FnOnce() -> DateTime<Utc>,
        then: impl FnOnce(PingOutcome) -> R,
    ) -> Option<R> {
        let mut entry = self.checks.get_mut(id)?;
        let input = request.at(now());
        Some(then(on_ping(entry.value_mut(), input)))
    }

    /// Mark the check down if due; `then` runs under the lock with the flip.
    pub fn expire_then<R>(
        &self,
        id: &CheckId,
        now: DateTime<Utc>,
        impaired: Impairment,
        then: impl FnOnce(Flip, RuntimeSnapshot) -> R,
    ) -> Option<R> {
        let mut entry = self.checks.get_mut(id)?;
        let check = entry.value_mut();
        let flip = on_deadline(check, now, impaired)?;
        Some(then(flip, RuntimeSnapshot::from(&*check)))
    }

    /// Pause the check; `then` runs under the lock with the flip.
    pub fn pause_then<R>(
        &self,
        id: &CheckId,
        now: DateTime<Utc>,
        then: impl FnOnce(Flip, RuntimeSnapshot) -> R,
    ) -> Option<R> {
        let mut entry = self.checks.get_mut(id)?;
        let check = entry.value_mut();
        let flip = pause(check, now)?;
        Some(then(flip, RuntimeSnapshot::from(&*check)))
    }

    /// Run `f` on the check while holding its lock; returns the updated copy.
    ///
    /// `f` must not change `id` or `ping_key`: the map and the `ping_index` are
    /// keyed by them and would silently disagree with the check. To change
    /// either, `insert` a replacement check (it fixes the index up).
    pub fn update_config(&self, id: &CheckId, f: impl FnOnce(&mut Check)) -> Option<Check> {
        let mut entry = self.checks.get_mut(id)?;
        f(entry.value_mut());
        Some(entry.value().clone())
    }

    /// When a DOWN flip held back by the `impaired` episode may happen (see
    /// `on_deadline`). `None` if the check is gone or has no deadline.
    pub fn resume_at(&self, id: &CheckId, impaired: Impairment) -> Option<DateTime<Utc>> {
        let c = self.checks.get(id)?;
        let due = deadline(c.value())?;
        Some(hold_end(due, c.grace, impaired))
    }

    pub fn deadline_of(&self, id: &CheckId) -> Option<DateTime<Utc>> {
        self.checks.get(id).and_then(|c| deadline(c.value()))
    }

    pub fn count_by_status(&self) -> [(Status, usize); 4] {
        let mut counts = Status::ALL.map(|s| (s, 0usize));
        self.for_each(|c| {
            if let Some(slot) = counts.iter_mut().find(|(s, _)| *s == c.status) {
                slot.1 += 1;
            }
        });
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::{Check, Status};
    use crate::domain::schedule::{deadline, period_secs};
    use chrono::{Duration, TimeZone, Utc};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    /// "Never impaired": the epoch, so no hold applies.
    fn never() -> Impairment {
        Impairment::default()
    }

    /// One impairment episode from `since` to `at`.
    fn episode(since: DateTime<Utc>, at: DateTime<Utc>) -> Impairment {
        Impairment { since, at }
    }

    fn check(status: Status) -> Check {
        // period 1h, grace 60s
        Check::new_for_test(period_secs(3600), Duration::seconds(60), status)
    }

    fn ping(kind: PingKind, at: DateTime<Utc>) -> PingInput {
        PingInput {
            kind,
            rid: None,
            at,
            method: "GET".into(),
            remote_addr: None,
            user_agent: None,
            body: String::new(),
        }
    }

    fn request(kind: PingKind) -> PingRequest {
        PingRequest {
            kind,
            rid: None,
            method: "GET".into(),
            remote_addr: None,
            user_agent: None,
            body: String::new(),
        }
    }

    /// Apply a ping to a registered check at the fixed time `at`.
    fn apply(r: &Registry, id: &CheckId, kind: PingKind, at: DateTime<Utc>) -> Option<PingOutcome> {
        r.apply_ping_then(id, request(kind), move || at, |o| o)
    }

    #[test]
    fn first_success_moves_new_to_up_without_notify() {
        let mut c = check(Status::New);
        let o = on_ping(&mut c, ping(PingKind::Success, t0()));
        assert_eq!(c.status, Status::Up);
        let flip = o.flip.expect("flip");
        assert_eq!((flip.from, flip.to), (Status::New, Status::Up));
        assert!(!flip.should_notify());
        assert_eq!(o.reschedule, deadline(&c));
        assert!(o.reschedule.is_some());
        assert_eq!(c.n_pings, 1);
        assert_eq!(c.last_ping_at, Some(t0()));
        assert_eq!(o.snapshot.n_pings, 1);
        // The record carries the number the ping got: n_pings after the increment.
        assert_eq!(o.record.n, 1);
        assert_eq!(o.record.kind, PingKind::Success);
    }

    #[test]
    fn success_on_up_has_no_flip_and_no_reschedule() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let o = on_ping(
            &mut c,
            ping(PingKind::Success, t0() + Duration::seconds(10)),
        );
        assert!(o.flip.is_none());
        assert!(o.reschedule.is_none());
    }

    #[test]
    fn fail_ping_moves_up_to_down() {
        let mut c = check(Status::Up);
        let o = on_ping(&mut c, ping(PingKind::Fail, t0()));
        let f = o.flip.unwrap();
        assert_eq!((f.from, f.to), (Status::Up, Status::Down));
        assert_eq!(f.reason, "ping: fail");
        assert!(f.should_notify());
    }

    #[test]
    fn exit_code_3_moves_up_to_down() {
        let mut c = check(Status::Up);
        let o = on_ping(&mut c, ping(PingKind::ExitCode(3), t0()));
        assert_eq!(o.flip.unwrap().reason, "ping: exit code 3");
        assert_eq!(c.status, Status::Down);
    }

    #[test]
    fn exit_code_0_is_success() {
        let mut c = check(Status::New);
        on_ping(&mut c, ping(PingKind::ExitCode(0), t0()));
        assert_eq!(c.status, Status::Up);
    }

    #[test]
    fn success_on_down_moves_to_up_and_notifies() {
        let mut c = check(Status::Down);
        let o = on_ping(&mut c, ping(PingKind::Success, t0()));
        let f = o.flip.unwrap();
        assert_eq!((f.from, f.to), (Status::Down, Status::Up));
        assert!(f.should_notify());
        assert!(o.reschedule.is_some());
    }

    #[test]
    fn fail_on_down_has_no_flip() {
        let mut c = check(Status::Down);
        let o = on_ping(&mut c, ping(PingKind::Fail, t0()));
        assert!(o.flip.is_none());
        assert_eq!(c.n_pings, 1);
    }

    #[test]
    fn log_ping_counts_but_changes_nothing() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let o = on_ping(&mut c, ping(PingKind::Log, t0() + Duration::seconds(5)));
        assert_eq!(c.n_pings, 1);
        assert_eq!(c.last_ping_at, Some(t0()));
        assert!(o.flip.is_none());
        assert!(o.reschedule.is_none());
    }

    #[test]
    fn start_sets_running_and_reschedules() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let at = t0() + Duration::seconds(30);
        let o = on_ping(&mut c, ping(PingKind::Start, at));
        assert_eq!(c.last_start_at, Some(at));
        assert_eq!(o.reschedule, Some(at + Duration::seconds(60)));
        assert!(o.flip.is_none());
    }

    #[test]
    fn completion_with_matching_rid_records_duration() {
        let mut c = check(Status::Up);
        let mut s = ping(PingKind::Start, t0());
        s.rid = Some("a".into());
        on_ping(&mut c, s);
        let mut done = ping(PingKind::Success, t0() + Duration::milliseconds(1500));
        done.rid = Some("a".into());
        let o = on_ping(&mut c, done);
        assert_eq!(o.record.duration_ms, Some(1500));
        assert_eq!(c.last_duration_ms, Some(1500));
        assert_eq!(c.last_start_at, None);
    }

    #[test]
    fn completion_with_other_rid_has_no_duration() {
        let mut c = check(Status::Up);
        let mut s = ping(PingKind::Start, t0());
        s.rid = Some("a".into());
        on_ping(&mut c, s);
        let mut done = ping(PingKind::Success, t0() + Duration::seconds(1));
        done.rid = Some("b".into());
        let o = on_ping(&mut c, done);
        assert_eq!(o.record.duration_ms, None);
        assert_eq!(c.last_start_at, Some(t0()));
    }

    #[test]
    fn ping_on_paused_resumes() {
        let mut c = check(Status::Paused);
        let o = on_ping(&mut c, ping(PingKind::Success, t0()));
        let f = o.flip.unwrap();
        assert_eq!((f.from, f.to), (Status::Paused, Status::Up));
        assert!(!f.should_notify());

        let mut c = check(Status::Paused);
        let o = on_ping(&mut c, ping(PingKind::Start, t0()));
        assert_eq!(c.status, Status::New);
        assert_eq!(o.flip.unwrap().to, Status::New);
    }

    #[test]
    fn on_deadline_before_deadline_is_noop() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        assert!(on_deadline(&mut c, t0() + Duration::seconds(3659), never()).is_none());
        assert_eq!(c.status, Status::Up);
    }

    #[test]
    fn on_deadline_after_deadline_marks_down() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let f = on_deadline(&mut c, t0() + Duration::seconds(3660), never()).unwrap();
        assert_eq!((f.from, f.to), (Status::Up, Status::Down));
        assert_eq!(f.reason, "deadline missed");

        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        c.last_start_at = Some(t0() + Duration::seconds(10));
        let f = on_deadline(&mut c, t0() + Duration::seconds(70), never()).unwrap();
        assert_eq!(f.reason, "run did not complete");
    }

    #[test]
    fn on_deadline_twice_flips_once() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let late = t0() + Duration::hours(2);
        assert!(on_deadline(&mut c, late, never()).is_some());
        assert!(on_deadline(&mut c, late, never()).is_none());
    }

    /// After ferroping was impaired at `t`, an overdue check is not marked
    /// down before `t + grace`: its pings may simply not have reached us.
    #[test]
    fn on_deadline_holds_for_one_grace_after_impairment() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0()); // due at t0 + 1h + 60s
        let t = t0() + Duration::hours(2);
        let impaired = episode(t, t);
        let held = t + Duration::seconds(59);
        assert!(on_deadline(&mut c, held, impaired).is_none());
        assert_eq!(c.status, Status::Up);
        let f = on_deadline(&mut c, t + Duration::seconds(60), impaired).unwrap();
        assert_eq!((f.from, f.to), (Status::Up, Status::Down));
    }

    /// An episode that keeps going (the last impairment is always recent) does
    /// not hold a flip past one grace after max(deadline, episode start).
    #[test]
    fn on_deadline_hold_is_capped_by_the_episode() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0()); // due at t0 + 1h + 60s
        let due = t0() + Duration::seconds(3660);
        let start = t0() + Duration::seconds(3600); // episode began before due
        let now = due + Duration::seconds(60);
        let ongoing = episode(start, now); // impaired right now, too
        assert!(on_deadline(&mut c, now - Duration::seconds(1), ongoing).is_none());
        assert!(on_deadline(&mut c, now, ongoing).is_some());
    }

    #[test]
    fn resume_at_is_the_end_of_the_hold() {
        let r = Registry::new();
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0() - Duration::hours(2)); // due t0 - 1h + 60s
        let id = c.id;
        r.insert(c);
        let g = Duration::seconds(60);
        // A restart at t0: one grace after it.
        assert_eq!(r.resume_at(&id, episode(t0(), t0())), Some(t0() + g));
        // A long episode, still going at t0 + 10 min: capped at start + grace.
        let long = episode(t0(), t0() + Duration::minutes(10));
        assert_eq!(r.resume_at(&id, long), Some(t0() + g));
        assert_eq!(r.resume_at(&uuid::Uuid::new_v4(), long), None);
    }

    #[test]
    fn pause_from_up_has_flip_and_clears_deadline() {
        let mut c = check(Status::Up);
        c.last_ping_at = Some(t0());
        let f = pause(&mut c, t0()).unwrap();
        assert_eq!((f.from, f.to), (Status::Up, Status::Paused));
        assert_eq!(deadline(&c), None);
        assert!(pause(&mut c, t0()).is_none());
    }

    #[test]
    fn last_ping_at_never_goes_backwards() {
        let r = Registry::new();
        let c = check(Status::New);
        let id = c.id;
        r.insert(c);
        // A run starts at t0+2s.
        apply(&r, &id, PingKind::Start, t0() + Duration::seconds(2)).unwrap();
        // First ping applied under the lock at t0+2s... then a second whose
        // input was built earlier (t0+1s) but which gets the lock at t0+3s.
        let t3 = t0() + Duration::seconds(3);
        let o = apply(&r, &id, PingKind::Success, t3).expect("check exists");
        assert_eq!(r.get(&id).unwrap().last_ping_at, Some(t3));
        // 3s - 2s = 1s; had the stale input time been used it would clamp to 0.
        assert_eq!(o.record.duration_ms, Some(1000));
    }

    #[test]
    fn registry_apply_ping_unknown_id_returns_none() {
        let r = Registry::new();
        assert!(apply(&r, &uuid::Uuid::new_v4(), PingKind::Success, t0()).is_none());
    }

    #[test]
    fn registry_tracks_checks() {
        let r = Registry::new();
        let c = check(Status::New);
        let id = c.id;
        r.insert(c);
        assert!(r.contains(&id));
        let o = apply(&r, &id, PingKind::Success, t0()).unwrap();
        assert_eq!(o.snapshot.status, Status::Up);
        assert_eq!(r.get(&id).unwrap().status, Status::Up);
        assert!(r.deadline_of(&id).is_some());
        let counts = r.count_by_status();
        assert!(counts.contains(&(Status::Up, 1)));
        let (flip, snap) = r
            .expire_then(&id, t0() + Duration::hours(2), never(), |f, s| (f, s))
            .unwrap();
        assert_eq!(flip.to, Status::Down);
        assert_eq!(snap.status, Status::Down);
        assert!(r.remove(&id).is_some());
        assert!(!r.contains(&id));
    }

    fn named(name: &str, status: Status, tags: &[&str]) -> Check {
        let mut c = check(status);
        c.name = name.to_string();
        c.tags = tags.iter().map(|t| t.to_string()).collect();
        c
    }

    fn key(c: &Check) -> (String, CheckId) {
        (c.name.to_lowercase(), c.id)
    }

    #[test]
    fn page_returns_sorted_slices_with_cursor() {
        let r = Registry::new();
        // Mixed case and a duplicate name: order is (lowercase name, id).
        for i in 0..249 {
            let name = if i % 2 == 0 {
                format!("Check-{i:03}")
            } else {
                format!("check-{i:03}")
            };
            r.insert(named(&name, Status::New, &[]));
        }
        r.insert(named("CHECK-000", Status::New, &[]));
        let all = ListFilter::default();

        let mut seen = Vec::new();
        let mut after = None;
        let mut sizes = Vec::new();
        loop {
            let page = r.page(&all, after.clone(), 100);
            if page.is_empty() {
                break;
            }
            sizes.push(page.len());
            // The cursor is the selection key returned with each row.
            after = page.last().map(|(k, _)| k.clone());
            for (k, c) in &page {
                assert_eq!(*k, key(c));
            }
            seen.extend(page.iter().map(|(k, _)| k.clone()));
        }
        assert_eq!(sizes, [100, 100, 50]);
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(seen, sorted, "pages are in (lowercase name, id) order");
        sorted.dedup();
        assert_eq!(sorted.len(), 250, "no check is skipped or repeated");
        assert!(r.page(&all, None, 0).is_empty());
    }

    /// The cursor comes from the key used to select the row: renaming the
    /// last row of a page afterwards does not make the next page skip rows.
    #[test]
    fn cursor_is_the_selection_key() {
        let r = Registry::new();
        for n in ["a", "b", "c", "d"] {
            r.insert(named(n, Status::New, &[]));
        }
        let all = ListFilter::default();
        let first = r.page(&all, None, 2);
        let (last_key, last) = first.last().unwrap().clone();
        assert_eq!(last.name, "b");
        r.update_config(&last.id, |c| c.name = "zz".into());
        let next: Vec<String> = r
            .page(&all, Some(last_key), 2)
            .into_iter()
            .map(|(_, c)| c.name)
            .collect();
        assert_eq!(next, ["c", "d"]);
    }

    #[test]
    fn filter_by_status_and_tag() {
        let r = Registry::new();
        r.insert(named("db-backup", Status::Down, &["prod", "db"]));
        r.insert(named("web-cron", Status::Up, &["prod"]));
        r.insert(named("Staging DB", Status::Down, &["staging"]));
        r.insert(named("logs", Status::Paused, &["Ops"]));
        let names = |f: ListFilter| -> Vec<String> {
            r.page(&f, None, 10)
                .into_iter()
                .map(|(_, c)| c.name)
                .collect()
        };

        let down = ListFilter {
            status: Some(Status::Down),
            ..Default::default()
        };
        assert_eq!(names(down), ["db-backup", "Staging DB"]);
        let prod = ListFilter {
            tag: Some("prod".into()),
            ..Default::default()
        };
        assert_eq!(names(prod), ["db-backup", "web-cron"]);
        let both = ListFilter {
            status: Some(Status::Down),
            tag: Some("prod".into()),
            q: None,
        };
        assert_eq!(names(both), ["db-backup"]);
        // `q` is a case-insensitive substring of the name or of a tag.
        let q = |s: &str| ListFilter {
            q: Some(s.into()),
            ..Default::default()
        };
        assert_eq!(names(q("DB")), ["db-backup", "Staging DB"]);
        assert_eq!(names(q("ops")), ["logs"]);
        assert!(names(q("nothing")).is_empty());
    }

    #[test]
    fn for_each_visits_every_check() {
        let r = Registry::new();
        r.insert(named("a", Status::Up, &[]));
        r.insert(named("b", Status::Down, &[]));
        let mut names = Vec::new();
        r.for_each(|c| names.push(c.name.clone()));
        names.sort();
        assert_eq!(names, ["a", "b"]);
        assert!(r.count_by_status().contains(&(Status::Down, 1)));
        let down = ListFilter {
            status: Some(Status::Down),
            ..Default::default()
        };
        assert_eq!(r.count(&down), 1);
        assert_eq!(r.count(&ListFilter::default()), 2);
    }

    #[test]
    fn registry_ping_index_follows_insert_and_remove() {
        let r = Registry::new();
        let c = check(Status::New);
        let (id, key) = (c.id, c.ping_key);
        assert_ne!(id, key);
        r.insert(c.clone());
        assert_eq!(r.id_for_ping_key(&key), Some(id));
        // The public id is not a ping key.
        assert_eq!(r.id_for_ping_key(&id), None);

        // Re-inserting with a new key drops the old one.
        let mut changed = c;
        changed.ping_key = uuid::Uuid::new_v4();
        r.insert(changed.clone());
        assert_eq!(r.id_for_ping_key(&key), None);
        assert_eq!(r.id_for_ping_key(&changed.ping_key), Some(id));

        r.remove(&id);
        assert_eq!(r.id_for_ping_key(&changed.ping_key), None);
    }
}
