//! The deadline scheduler: turns "no ping arrived in time" into a `down` flip.
//!
//! It keeps a `DeadlineQueue` (a min-heap of `(deadline, check id)`) and sleeps
//! until the earliest entry. Pings do **not** talk to the scheduler on every request — that
//! would be a channel message per ping. Instead it reschedules *lazily*: when an
//! entry pops, it asks the registry for the check's current deadline. If the
//! check was pinged meanwhile, the deadline is later, so the entry is simply
//! pushed back with the new time. Callers only send `schedule()` when a deadline
//! is created or may have moved *earlier* (first ping, recovery, start ping,
//! config change). After expiring a check, the scheduler re-reads its deadline
//! itself, because a ping may have arrived while it waited for a writer slot.
//!
//! After ferroping itself was impaired (see `Metrics::impairment`), a due
//! check is not flipped until the hold ends (at most one grace late, see
//! `state::on_deadline`); the scheduler pushes it back at that time instead.
//! It also notices wall-clock jumps by comparing wall time with tokio's
//! monotonic `Instant`, and counts them as impairments.
//!
//! Rust concepts shown here:
//! - `BinaryHeap` is a max-heap; wrapping entries in `std::cmp::Reverse` turns it
//!   into a min-heap.
//! - `Arc<T>`: shared ownership of the registry between this task and the HTTP
//!   handlers.
//! - An unbounded channel used as a mailbox for a long-running task.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::common::clock::Clock;
use crate::common::metrics::Metrics;
use crate::domain::model::CheckId;
use crate::domain::state::Registry;
use crate::tasks::writer::WriteEvent;

/// Cheap, cloneable handle used to tell the scheduler about deadlines.
#[derive(Debug, Clone)]
pub struct SchedulerHandle {
    tx: mpsc::UnboundedSender<(CheckId, DateTime<Utc>)>,
    len: Arc<AtomicUsize>,
}

impl SchedulerHandle {
    /// Make sure the scheduler wakes up no later than `at` for this check.
    pub fn schedule(&self, id: CheckId, at: DateTime<Utc>) {
        // Fails only if the scheduler has stopped (shutdown); nothing to do then.
        let _ = self.tx.send((id, at));
    }

    /// Number of checks currently tracked by the scheduler.
    pub fn queue_len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }
}

/// A min-heap of deadlines holding at most one *live* entry per check.
///
/// `scheduled` remembers the time each check is currently scheduled for. A
/// heap entry whose time differs from it is stale and skipped when popped, so
/// repeated rescheduling cannot make the heap grow without bound.
#[derive(Debug, Default)]
pub(crate) struct DeadlineQueue {
    heap: BinaryHeap<Reverse<(DateTime<Utc>, CheckId)>>,
    scheduled: HashMap<CheckId, DateTime<Utc>>,
}

impl DeadlineQueue {
    /// Schedule `id` at `at` unless it is already scheduled at or before `at`.
    pub fn push(&mut self, id: CheckId, at: DateTime<Utc>) {
        match self.scheduled.get(&id) {
            Some(existing) if *existing <= at => {}
            _ => {
                self.scheduled.insert(id, at);
                self.heap.push(Reverse((at, id)));
            }
        }
    }

    /// Remove and return every check whose scheduled time is `<= now`.
    pub fn pop_due(&mut self, now: DateTime<Utc>) -> Vec<CheckId> {
        let mut due = Vec::new();
        while let Some(Reverse((at, id))) = self.heap.peek().copied() {
            if at > now {
                break;
            }
            self.heap.pop();
            if self.scheduled.get(&id) == Some(&at) {
                self.scheduled.remove(&id);
                due.push(id);
            }
        }
        due
    }

    /// Earliest live time, skipping stale heap entries.
    pub fn next_at(&mut self) -> Option<DateTime<Utc>> {
        while let Some(Reverse((at, id))) = self.heap.peek().copied() {
            if self.scheduled.get(&id) == Some(&at) {
                return Some(at);
            }
            self.heap.pop();
        }
        None
    }

    /// Number of checks scheduled.
    pub fn len(&self) -> usize {
        self.scheduled.len()
    }
}

/// Longest single sleep; keeps the loop robust against wall-clock jumps.
const MAX_SLEEP: std::time::Duration = std::time::Duration::from_secs(60);

pub fn spawn_scheduler(
    registry: Arc<Registry>,
    writer_tx: mpsc::Sender<WriteEvent>,
    clock: Arc<dyn Clock>,
    metrics: Arc<Metrics>,
) -> (SchedulerHandle, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<(CheckId, DateTime<Utc>)>();
    let len = Arc::new(AtomicUsize::new(0));
    let len_task = len.clone();
    let join = tokio::spawn(async move {
        let mut queue = DeadlineQueue::default();
        let mut last = (clock.now(), tokio::time::Instant::now());
        loop {
            // 0. Did the wall clock jump ahead? Then deadlines look missed
            //    although no ping could have arrived in the skipped time.
            let now = clock.now();
            let mono = tokio::time::Instant::now();
            if wall_clock_jumped(last, (now, mono)) {
                tracing::warn!(%now, "wall clock jumped ahead; holding DOWN flips for one grace period");
                metrics.note_impaired(now);
            }
            last = (now, mono);
            // 1. Handle every check that is due now.
            for id in queue.pop_due(now) {
                match registry.deadline_of(&id) {
                    None => {}                               // deleted, paused, already down…
                    Some(d) if d > now => queue.push(id, d), // pinged meanwhile
                    Some(_) => {
                        if !expire_due(&registry, &writer_tx, &metrics, &id, now).await {
                            return; // writer gone: shutting down
                        }
                        // `expire_due` may have waited for a writer slot, and a
                        // ping can land meanwhile: the check then stays Up with
                        // a later deadline, and nobody else would reschedule
                        // it. Ask again; a check that went down has no deadline.
                        match registry.deadline_of(&id) {
                            None => {}
                            Some(d) if d > now => queue.push(id, d),
                            // Still overdue but not down: the flip was held
                            // because ferroping was impaired. Look again when
                            // the hold ends; a ping before then wins, because
                            // the pop above sees the later deadline.
                            Some(_) => {
                                if let Some(at) = registry.resume_at(&id, metrics.impairment()) {
                                    queue.push(id, at);
                                }
                            }
                        }
                    }
                }
            }
            len_task.store(queue.len(), Ordering::Relaxed);
            // 2. Sleep until the next deadline, or until someone schedules one.
            let sleep_for = queue
                .next_at()
                .map(|at| (at - clock.now()).to_std().unwrap_or_default())
                .unwrap_or(MAX_SLEEP)
                .min(MAX_SLEEP);
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some((id, at)) => {
                        queue.push(id, at);
                        // Drain the mailbox so a burst costs one loop iteration.
                        while let Ok((id, at)) = rx.try_recv() {
                            queue.push(id, at);
                        }
                    }
                    None => return, // all handles dropped
                },
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    });
    (SchedulerHandle { tx, len }, join)
}

/// Wall time may run ahead of monotonic time by this much between two loop
/// iterations before it counts as a jump. Generous, so NTP slewing and
/// scheduling delays never trigger it.
const CLOCK_JUMP_THRESHOLD: chrono::TimeDelta = chrono::TimeDelta::seconds(30);

/// True if the wall clock moved ahead of tokio's monotonic clock by more than
/// `CLOCK_JUMP_THRESHOLD` between `before` and `after`. Monotonic time does
/// not move with NTP steps (and on Linux does not count a suspended VM), so
/// the difference is time in which no ping could reach us.
fn wall_clock_jumped(
    before: (DateTime<Utc>, tokio::time::Instant),
    after: (DateTime<Utc>, tokio::time::Instant),
) -> bool {
    let wall = after.0 - before.0;
    let mono = chrono::TimeDelta::from_std(after.1 - before.1).unwrap_or(chrono::TimeDelta::MAX);
    wall.checked_sub(&mono)
        .is_some_and(|ahead| ahead > CLOCK_JUMP_THRESHOLD)
}

/// Mark a due check down and queue its flip. Returns `false` once the writer
/// has stopped.
///
/// The writer slot is reserved *before* the state changes, and the flip is
/// queued while the check is still locked. Waiting for a slot with the state
/// already changed would let a ping slip in and be queued ahead of this flip.
pub(crate) async fn expire_due(
    registry: &Registry,
    writer_tx: &mpsc::Sender<WriteEvent>,
    metrics: &Metrics,
    id: &CheckId,
    now: DateTime<Utc>,
) -> bool {
    let Ok(permit) = writer_tx.reserve().await else {
        return false;
    };
    registry.expire_then(id, now, metrics.impairment(), |flip, snapshot| {
        tracing::info!(check = %id, reason = %flip.reason, "check is down");
        permit.send(WriteEvent::Flip { flip, snapshot });
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::clock::TokioClock;
    use crate::domain::model::{Check, PingKind, Status};
    use crate::domain::schedule::period_secs;
    use crate::domain::state::PingRequest;
    use crate::tasks::writer::WriteEvent;
    use chrono::{Duration as CDuration, TimeZone, Utc};
    use std::time::Duration;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    struct Harness {
        registry: Arc<Registry>,
        handle: SchedulerHandle,
        rx: mpsc::Receiver<WriteEvent>,
        clock: Arc<TokioClock>,
        metrics: Arc<Metrics>,
    }

    fn harness() -> Harness {
        harness_with(Metrics::default())
    }

    fn harness_with(metrics: Metrics) -> Harness {
        let registry = Arc::new(Registry::new());
        let (tx, rx) = mpsc::channel(16);
        let clock = Arc::new(TokioClock::new(t0()));
        let metrics = Arc::new(metrics);
        let (handle, _join) = spawn_scheduler(registry.clone(), tx, clock.clone(), metrics.clone());
        Harness {
            registry,
            handle,
            rx,
            clock,
            metrics,
        }
    }

    /// Metrics that say ferroping was impaired (e.g. started) at `at`.
    fn impaired_at(at: DateTime<Utc>) -> Metrics {
        let m = Metrics::default();
        m.note_impaired(at);
        m
    }

    /// An Up check (period 60s, grace 10s) whose deadline passed long before
    /// t0, i.e. while ferroping was not running. Scheduled the way
    /// `app::build_with` does at startup.
    fn overdue_check(h: &Harness) -> uuid::Uuid {
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0() - CDuration::hours(1));
        let id = c.id;
        h.registry.insert(c);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        id
    }

    /// An Up check pinged at t0 with period 60s and grace 10s → deadline t0+70s.
    fn up_check(h: &Harness) -> uuid::Uuid {
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0());
        let id = c.id;
        h.registry.insert(c);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        id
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

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn expect_down(ev: WriteEvent) -> crate::domain::model::Flip {
        match ev {
            WriteEvent::Flip { flip, snapshot } => {
                assert_eq!(flip.to, Status::Down);
                assert_eq!(snapshot.status, Status::Down);
                flip
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// While the writer queue is full, a due check must stay unchanged in
    /// memory: the slot is reserved first, then the state changes and the flip
    /// is queued together. Otherwise a ping arriving in the gap is queued
    /// before this flip, and the writer replays them in the wrong order
    /// (a false DOWN alert, and a database status that disagrees with memory).
    #[tokio::test]
    async fn expire_waits_for_a_writer_slot_before_changing_state() {
        let registry = Arc::new(Registry::new());
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0());
        let id = c.id;
        registry.insert(c);
        let (tx, mut rx) = mpsc::channel(1);
        let snap = crate::domain::state::RuntimeSnapshot::from(&registry.get(&id).unwrap());
        let filler = crate::domain::model::Flip {
            check_id: id,
            from: Status::New,
            to: Status::Up,
            at: t0(),
            reason: "filler".into(),
        };
        tx.send(WriteEvent::Flip {
            flip: filler,
            snapshot: snap,
        })
        .await
        .unwrap();

        let now = t0() + CDuration::seconds(120);
        let task = tokio::spawn({
            let (registry, tx) = (registry.clone(), tx.clone());
            async move { expire_due(&registry, &tx, &Metrics::default(), &id, now).await }
        });
        settle().await;
        assert_eq!(
            registry.get(&id).unwrap().status,
            Status::Up,
            "state changed while the flip could not be queued"
        );

        rx.recv().await.unwrap(); // free the slot
        assert!(task.await.unwrap());
        assert_eq!(registry.get(&id).unwrap().status, Status::Down);
        expect_down(rx.recv().await.unwrap());
    }

    /// The scheduler waits for a writer slot with no lock held. A success ping
    /// on an Up check that lands in that gap moves the deadline later but does
    /// not call `schedule()` (it only does so when a deadline moves earlier).
    /// The scheduler must then put the check back in its queue itself;
    /// otherwise the check is never watched again and a dead job never alerts.
    #[tokio::test(start_paused = true)]
    async fn ping_during_expire_keeps_check_scheduled() {
        let registry = Arc::new(Registry::new());
        let (tx, mut rx) = mpsc::channel(1);
        let clock = Arc::new(TokioClock::new(t0()));
        let (handle, _join) = spawn_scheduler(
            registry.clone(),
            tx.clone(),
            clock.clone(),
            Arc::new(Metrics::default()),
        );

        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0());
        let id = c.id;
        let snap = crate::domain::state::RuntimeSnapshot::from(&c);
        registry.insert(c);
        handle.schedule(id, registry.deadline_of(&id).unwrap());
        // Fill the only writer slot so the scheduler has to wait.
        let filler = crate::domain::model::Flip {
            check_id: id,
            from: Status::New,
            to: Status::Up,
            at: t0(),
            reason: "filler".into(),
        };
        tx.send(WriteEvent::Flip {
            flip: filler,
            snapshot: snap,
        })
        .await
        .unwrap();

        tokio::time::advance(Duration::from_secs(71)).await; // past t0+70
        settle().await; // scheduler is now parked in reserve()
        let o = registry
            .apply_ping_then(&id, request(PingKind::Success), || clock.now(), |o| o)
            .unwrap();
        assert!(o.reschedule.is_none(), "Up → Up does not reschedule");
        rx.recv().await.unwrap(); // free the slot
        settle().await;
        assert!(rx.try_recv().is_err(), "the ping postponed the deadline");

        tokio::time::advance(Duration::from_secs(71)).await; // past the new deadline
        settle().await;
        expect_down(rx.try_recv().expect("check must still be scheduled"));
    }

    #[tokio::test(start_paused = true)]
    async fn missed_deadline_emits_down_flip() {
        let mut h = harness();
        up_check(&h);
        tokio::time::advance(Duration::from_secs(69)).await;
        settle().await;
        assert!(h.rx.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        let f = expect_down(h.rx.try_recv().expect("flip"));
        assert_eq!(f.reason, "deadline missed");
    }

    #[tokio::test(start_paused = true)]
    async fn ping_before_deadline_postpones_lazily() {
        let mut h = harness();
        let id = up_check(&h);
        tokio::time::advance(Duration::from_secs(50)).await;
        // Registry updated, scheduler NOT told: it must notice lazily.
        h.registry
            .apply_ping_then(&id, request(PingKind::Success), || h.clock.now(), |o| o)
            .unwrap();
        tokio::time::advance(Duration::from_secs(21)).await; // t=71s
        settle().await;
        assert!(h.rx.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(50)).await; // t=121s > 50+70
        settle().await;
        expect_down(h.rx.try_recv().expect("flip"));
    }

    #[tokio::test(start_paused = true)]
    async fn earlier_deadline_from_start_ping_is_honoured() {
        let mut h = harness();
        let mut c = Check::new_for_test(period_secs(3600), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0());
        let id = c.id;
        h.registry.insert(c);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        tokio::time::advance(Duration::from_secs(10)).await;
        let o = h
            .registry
            .apply_ping_then(&id, request(PingKind::Start), || h.clock.now(), |o| o)
            .unwrap();
        h.handle.schedule(id, o.reschedule.unwrap());
        tokio::time::advance(Duration::from_secs(11)).await; // t=21s > start+10
        settle().await;
        let f = expect_down(h.rx.try_recv().expect("flip"));
        assert_eq!(f.reason, "run did not complete");
    }

    #[tokio::test(start_paused = true)]
    async fn deleted_check_is_dropped() {
        let mut h = harness();
        let id = up_check(&h);
        h.registry.remove(&id);
        tokio::time::advance(Duration::from_secs(200)).await;
        settle().await;
        assert!(h.rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn duplicate_entries_flip_once() {
        let mut h = harness();
        let id = up_check(&h);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        tokio::time::advance(Duration::from_secs(200)).await;
        settle().await;
        expect_down(h.rx.try_recv().expect("flip"));
        assert!(h.rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn past_deadline_at_schedule_time_fires_immediately() {
        let mut h = harness();
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(0), Status::Up);
        c.last_ping_at = Some(t0() - CDuration::hours(1));
        let id = c.id;
        h.registry.insert(c);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        settle().await;
        expect_down(h.rx.try_recv().expect("flip"));
    }

    /// After a restart nobody could ping us while we were down, so an overdue
    /// check gets one grace period to report in before it is marked down.
    #[tokio::test(start_paused = true)]
    async fn restart_holds_overdue_checks_for_one_grace() {
        let mut h = harness_with(impaired_at(t0()));
        overdue_check(&h);
        settle().await;
        assert!(h.rx.try_recv().is_err(), "no flip at startup");
        tokio::time::advance(Duration::from_secs(9)).await;
        settle().await;
        assert!(h.rx.try_recv().is_err(), "no flip before t0 + grace");
        tokio::time::advance(Duration::from_secs(2)).await; // t0 + 11s
        settle().await;
        let f = expect_down(h.rx.try_recv().expect("flip after the hold"));
        assert_eq!(f.reason, "deadline missed");
        assert!(h.rx.try_recv().is_err(), "exactly one flip");
    }

    /// A ping that arrives during the hold wins: the check stays up and is
    /// watched again from its new deadline.
    #[tokio::test(start_paused = true)]
    async fn ping_during_hold_cancels_the_flip() {
        let mut h = harness_with(impaired_at(t0()));
        let id = overdue_check(&h);
        settle().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        // The scheduler is not told: an Up → Up ping never reschedules.
        h.registry
            .apply_ping_then(&id, request(PingKind::Success), || h.clock.now(), |o| o)
            .unwrap();
        tokio::time::advance(Duration::from_secs(10)).await; // past t0 + grace
        settle().await;
        assert!(h.rx.try_recv().is_err(), "the ping cancelled the flip");
        assert_eq!(h.registry.get(&id).unwrap().status, Status::Up);
        // Still watched: the new deadline (5s + 70s) is honoured.
        tokio::time::advance(Duration::from_secs(61)).await; // t0 + 76s
        settle().await;
        expect_down(h.rx.try_recv().expect("check must still be scheduled"));
    }

    /// Impairments that never stop (a 503 every 10 s, say from one job
    /// looping on its ping URL) must not suppress alerts forever: a check
    /// flips at most one grace after max(its deadline, the episode start).
    #[tokio::test(start_paused = true)]
    async fn continuous_503s_delay_a_flip_by_at_most_one_grace() {
        let mut h = harness();
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(30), Status::Up);
        c.last_ping_at = Some(t0()); // due at t0 + 90s
        let id = c.id;
        h.registry.insert(c);
        h.handle.schedule(id, h.registry.deadline_of(&id).unwrap());
        h.metrics.note_impaired(h.clock.now()); // the episode starts at t0
        let mut flipped_at = None;
        for s in 1..=200 {
            tokio::time::advance(Duration::from_secs(1)).await;
            settle().await;
            if s % 10 == 0 {
                h.metrics.note_impaired(h.clock.now());
            }
            if let Ok(ev) = h.rx.try_recv() {
                let f = expect_down(ev);
                flipped_at = Some(h.clock.now());
                assert_eq!(f.at, h.clock.now());
                break;
            }
        }
        // max(t0 + 90s, t0) + 30s grace.
        assert_eq!(flipped_at, Some(t0() + CDuration::seconds(120)));
    }

    /// RF-2: a check that was already down before the restart already sent its
    /// alert. Restarting must not send another one, now or after the hold.
    #[tokio::test(start_paused = true)]
    async fn already_down_check_stays_down_without_new_alert() {
        let mut h = harness_with(impaired_at(t0()));
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Down);
        c.last_ping_at = Some(t0() - CDuration::hours(1));
        let id = c.id;
        h.registry.insert(c);
        // Even if something schedules it, a down check has no deadline.
        h.handle.schedule(id, t0() - CDuration::minutes(30));
        for _ in 0..5 {
            tokio::time::advance(Duration::from_secs(60)).await;
            settle().await;
        }
        assert!(
            h.rx.try_recv().is_err(),
            "no flip for an already-down check"
        );
        assert_eq!(h.registry.get(&id).unwrap().status, Status::Down);
    }

    /// The wall clock jumping ahead (NTP step, VM resumed) makes every
    /// deadline look missed at once although no ping could arrive meanwhile.
    /// The scheduler notices that wall time outran tokio's monotonic time and
    /// treats it like an impairment.
    #[tokio::test(start_paused = true)]
    async fn wall_clock_jump_marks_impaired() {
        let registry = Arc::new(Registry::new());
        let (tx, mut rx) = mpsc::channel(16);
        let clock = Arc::new(crate::common::clock::JumpClock::new(t0()));
        let metrics = Arc::new(Metrics::default());
        let (handle, _join) = spawn_scheduler(registry.clone(), tx, clock.clone(), metrics.clone());
        let mut c = Check::new_for_test(period_secs(60), CDuration::seconds(10), Status::Up);
        c.last_ping_at = Some(t0()); // due at t0 + 70s
        let id = c.id;
        registry.insert(c);
        handle.schedule(id, registry.deadline_of(&id).unwrap());
        settle().await;

        clock.jump(CDuration::minutes(5));
        tokio::time::advance(Duration::from_secs(1)).await;
        // Wake the loop (any schedule() does); the deadline now looks 4 min late.
        handle.schedule(id, registry.deadline_of(&id).unwrap());
        settle().await;
        let jumped = t0() + CDuration::seconds(301);
        assert_eq!(metrics.impaired_at(), jumped);
        assert!(rx.try_recv().is_err(), "no flip right after the jump");
        tokio::time::advance(Duration::from_secs(9)).await;
        settle().await;
        assert!(rx.try_recv().is_err(), "no flip before jump + grace");
        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        expect_down(rx.try_recv().expect("flip after the hold"));
    }

    /// Normal sleeping (wall and tokio time moving together) is not a jump.
    #[tokio::test(start_paused = true)]
    async fn steady_time_is_not_a_jump() {
        let mut h = harness();
        up_check(&h);
        tokio::time::advance(Duration::from_secs(300)).await;
        settle().await;
        expect_down(h.rx.try_recv().expect("flip"));
        assert_eq!(h.metrics.impaired_at(), DateTime::<Utc>::default());
    }

    #[test]
    fn queue_keeps_at_most_one_live_entry_per_check() {
        let mut q = DeadlineQueue::default();
        let id = uuid::Uuid::new_v4();
        q.push(id, t0() + CDuration::seconds(10));
        q.push(id, t0() + CDuration::seconds(20)); // later: ignored
        q.push(id, t0() + CDuration::seconds(30));
        assert_eq!(q.len(), 1);
        q.push(id, t0() + CDuration::seconds(5)); // earlier: replaces
        let due = q.pop_due(t0() + CDuration::seconds(60));
        assert_eq!(due, vec![id]);
        assert!(q.pop_due(t0() + CDuration::seconds(60)).is_empty());
        assert_eq!(q.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_postponement_does_not_grow_queue() {
        let h = harness();
        let id = up_check(&h);
        for _ in 0..50 {
            tokio::time::advance(Duration::from_secs(30)).await;
            let o = h
                .registry
                .apply_ping_then(&id, request(PingKind::Start), || h.clock.now(), |o| o)
                .unwrap();
            h.handle.schedule(id, o.reschedule.unwrap());
            h.registry
                .apply_ping_then(&id, request(PingKind::Success), || h.clock.now(), |o| o)
                .unwrap();
            settle().await;
        }
        assert!(h.handle.queue_len() <= 2, "len {}", h.handle.queue_len());
    }
}
