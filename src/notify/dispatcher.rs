//! The dispatcher task: delivers rows of the `outbox` table.
//!
//! It wakes up when the writer commits new outbox rows (`Notify`) or when the
//! next retry is due, sends every due row (several at once), and records the
//! result. Failed sends are retried with exponential backoff (10 s, 30 s,
//! 90 s, … capped at one hour), for about a day: after `MAX_ATTEMPTS` (30)
//! attempts the row is marked `failed`. Because rows live in SQLite, pending
//! notifications survive restarts.
//!
//! Three rules keep alerts in order and endpoints happy:
//! - For one (check, channel), only the oldest pending row is ever picked
//!   (`outbox::due`), so an Up is never sent before the Down it ends.
//! - Rows for the same channel are sent one at a time; different channels run
//!   in parallel. A burst to one endpoint is what trips its rate limit. A pass
//!   takes at most `PER_CHANNEL_BATCH` rows per channel, and once a channel
//!   times out, cannot be reached or rate-limits us, its other rows wait for
//!   the next pass untouched, so one bad endpoint cannot hold the pass (and
//!   every other channel's alerts) for minutes. The channel is then paused
//!   (in memory) until its `Retry-After`, or for the first backoff step, so
//!   the passes that follow do not try it again at once.
//! - An HTTP 429 is not a failure: the row waits for `Retry-After` (at most
//!   one hour) and keeps its attempts. So that a row rate limited for good
//!   does not stay pending forever, any row older than `retry_budget()` (the
//!   whole backoff schedule, about a day) is given up after its next failed
//!   try, whatever its attempt count.
//!
//! Rust concepts shown here:
//! - `JoinSet`: a group of spawned tasks you can await one by one.
//! - `Semaphore`: a counter of permits; `acquire_owned` waits for a free one,
//!   and dropping the permit gives it back.
//! - `HashMap::entry(..).or_insert_with(..)`: get or create a value per key.
//! - `AtomicBool`: a flag that concurrent tasks can set and read without a lock.
//! - `Arc<Mutex<..>>`: state shared by every clone of the dispatcher (the
//!   channel pauses). A `std::sync::Mutex` is fine here: it is never held
//!   across an `.await`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use super::{Notification, NotifyError, TargetPolicy, build_notifier};
use crate::common::clock::Clock;
use crate::common::metrics::{Metrics, add};
use crate::db::{DbResult, outbox};

/// Failed sends before a row is given up on. With [`backoff`] that is about a
/// day of retrying, so an endpoint that is down overnight still gets the alert.
pub const MAX_ATTEMPTS: i64 = 30;
/// (Shorter in unit tests, which wait for it in real time.)
pub const SEND_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
const BATCH: u32 = 100;
/// Notifications in flight at once.
const CONCURRENCY: usize = 16;
/// Rows of one channel taken in one pass. They go one at a time, so this bounds
/// how long a slow channel can make the pass last; the rest wait, untouched.
const PER_CHANNEL_BATCH: u32 = 10;
const MAX_IDLE: Duration = Duration::from_secs(60);
/// Longest wait a `Retry-After` can ask for; a longer one is cut to this.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(3600);
/// Shortest wait after a 429, even for `Retry-After: 0`: a rate-limited send
/// spends no attempt, so without a floor it could be retried in a tight loop.
const MIN_RATE_LIMIT_WAIT: Duration = Duration::from_secs(1);

/// Longest wait between two attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// Wait before the next attempt after `attempts` failures:
/// 10 s × 3^(attempts − 1), at most an hour (10 s, 30 s, 90 s, 270 s, 810 s,
/// 2430 s, then 3600 s each time).
pub fn backoff(attempts: i64) -> Duration {
    // The exponent is clamped first: 3^7 × 10 s is already past the cap, and
    // an unclamped `pow` would overflow for a large count.
    let exp = u32::try_from(attempts.saturating_sub(1))
        .unwrap_or(0)
        .min(7);
    Duration::from_secs(10 * 3u64.pow(exp)).min(MAX_BACKOFF)
}

/// How long a row is retried at most, counted from its flip: the sum of
/// [`backoff`] over [`MAX_ATTEMPTS`] attempts (about 25 h).
pub fn retry_budget() -> Duration {
    (1..=MAX_ATTEMPTS).map(backoff).sum()
}

/// How long to wait after a 429: what `Retry-After` asked for, or the normal
/// backoff without one, kept between [`MIN_RATE_LIMIT_WAIT`] and
/// [`MAX_RATE_LIMIT_WAIT`].
fn rate_limit_wait(retry_after: Option<Duration>, attempts: i64) -> Duration {
    retry_after
        .unwrap_or(backoff(attempts.max(1)))
        .clamp(MIN_RATE_LIMIT_WAIT, MAX_RATE_LIMIT_WAIT)
}

/// Channels that stalled, and until when they are left alone.
///
/// A stalled channel's rows that a pass skipped are still due, so without
/// this the next pass, which starts at once, would try the channel again:
/// for a channel answering 429, one more request per pass through its whole
/// backlog. Kept in memory only: after a restart, one try per channel finds
/// out again.
#[derive(Clone, Default)]
pub struct Pauses(Arc<Mutex<HashMap<uuid::Uuid, DateTime<Utc>>>>);

impl Pauses {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<uuid::Uuid, DateTime<Utc>>> {
        // A panic while holding this lock cannot leave the map half-updated
        // (each change is one insert or retain), so a poisoned lock is safe
        // to keep using.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Leave `channel` alone until `until` (or longer, if already paused).
    fn pause(&self, channel: uuid::Uuid, until: DateTime<Utc>) {
        let mut map = self.lock();
        let t = map.entry(channel).or_insert(until);
        *t = (*t).max(until);
    }

    /// Channels still paused at `now`; pauses that are over are dropped.
    fn active(&self, now: DateTime<Utc>) -> HashSet<uuid::Uuid> {
        let mut map = self.lock();
        map.retain(|_, until| *until > now);
        map.keys().copied().collect()
    }

    /// When the earliest pause still running at `now` ends.
    fn next_end(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.lock().values().copied().filter(|t| *t > now).min()
    }
}

/// One channel's queue within one pass of `run_once`.
struct Lane {
    /// One permit: the channel's rows take turns.
    turn: Semaphore,
    /// Set when a send to this channel timed out, could not connect or was
    /// rate limited: its remaining rows in this pass are skipped.
    stalled: AtomicBool,
}

/// Everything needed to deliver outbox rows.
#[derive(Clone)]
pub struct Dispatcher {
    pub pool: SqlitePool,
    pub http: reqwest::Client,
    pub base_url: String,
    pub metrics: Arc<Metrics>,
    /// Read after each send, to stamp its result and schedule its retry.
    pub clock: Arc<dyn Clock>,
    /// Stalled channels and when they may be tried again.
    pub pauses: Pauses,
    /// Which targets may be sent to; checked again before every send.
    pub target_policy: TargetPolicy,
    /// Time zone for the times in message texts (`notify_timezone`).
    pub tz: chrono_tz::Tz,
}

impl Dispatcher {
    /// Send every row due at `now`. Returns how many were attempted (sent,
    /// failed or rescheduled); rows left for the next pass are not counted.
    ///
    /// Rows are sent concurrently (at most [`CONCURRENCY`] at a time), so one
    /// slow or unreachable endpoint cannot hold up every other alert, but rows
    /// for the same channel go one at a time, at most [`PER_CHANNEL_BATCH`] of
    /// them, and stop after the channel stalls. Each row is still marked on
    /// its own, so delivery stays at-least-once.
    pub async fn run_once(&self, now: DateTime<Utc>) -> DbResult<usize> {
        let paused = self.pauses.active(now);
        let skip = |id: &str| {
            id.parse::<uuid::Uuid>()
                .is_ok_and(|id| paused.contains(&id))
        };
        let items = outbox::due(&self.pool, now, PER_CHANNEL_BATCH, BATCH, skip).await?;
        let mut attempted = 0;
        let limit = Arc::new(Semaphore::new(CONCURRENCY));
        // One lane per channel. (`outbox::due` already took at most
        // PER_CHANNEL_BATCH rows of each.)
        let mut lanes: HashMap<uuid::Uuid, Arc<Lane>> = HashMap::new();
        let mut sends = JoinSet::new();
        // The first database error, reported once every send has finished.
        let mut first_err = None;
        for item in items {
            let item = match item {
                Ok(item) => item,
                Err(bad) => {
                    // Retrying cannot fix a row that does not decode, so fail
                    // it for good; the rows behind it still get sent.
                    let marked = outbox::mark_failed(
                        &self.pool,
                        bad.id,
                        MAX_ATTEMPTS,
                        &format!("unreadable row: {}", bad.error),
                        self.clock.now().max(now),
                    )
                    .await;
                    // No early return on error: sends already spawned would be
                    // aborted when `sends` is dropped, after the endpoint may
                    // have got them but before they are marked, so they would
                    // be sent twice. Note the error and carry on.
                    attempted += 1;
                    match marked {
                        Ok(()) => {
                            add(&self.metrics.notifications_failed_total, 1);
                            tracing::error!(outbox_id = bad.id, error = %bad.error, "outbox row unreadable, marked failed");
                        }
                        Err(e) => {
                            first_err.get_or_insert(e);
                        }
                    }
                    continue;
                }
            };
            let lane = lanes.entry(item.channel.id).or_insert_with(|| {
                Arc::new(Lane {
                    turn: Semaphore::new(1),
                    stalled: AtomicBool::new(false),
                })
            });
            // `Dispatcher` is cheap to clone (a pool, a client and Arcs).
            let (d, limit, lane) = (self.clone(), limit.clone(), lane.clone());
            sends.spawn(async move {
                // Channel first, then a global slot: a row waiting for its
                // channel must not sit on one of the CONCURRENCY slots.
                let _turn = lane.turn.acquire().await;
                if lane.stalled.load(Ordering::Relaxed) {
                    return Ok(false); // skipped, untouched: no attempt spent
                }
                let _slot = limit.acquire_owned().await;
                if d.deliver(item, now).await? {
                    lane.stalled.store(true, Ordering::Relaxed);
                }
                Ok(true)
            });
        }
        // Wait for every send.
        while let Some(done) = sends.join_next().await {
            match done {
                Ok(Ok(true)) => attempted += 1,
                Ok(Ok(false)) => {}
                Ok(Err(e)) => {
                    first_err.get_or_insert(e);
                }
                Err(e) => tracing::error!(error = %e, "notification task panicked"),
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(attempted),
        }
    }

    /// When to look again after a pass at `now` that attempted nothing: the
    /// next row to become due, or the end of the next channel pause,
    /// whichever comes first. `None`: nothing is waiting.
    ///
    /// Rows already due at `now` that the pass left alone are not counted:
    /// they wait behind an older row of their (check, channel) or on a paused
    /// channel, and waking for them would spin without sending anything.
    pub async fn next_wake(&self, now: DateTime<Utc>) -> DbResult<Option<DateTime<Utc>>> {
        let row = outbox::next_due_after(&self.pool, now).await?;
        let pause = self.pauses.next_end(now);
        Ok(row.into_iter().chain(pause).min())
    }

    /// Send one outbox row and record the result. Returns `true` when the
    /// channel looks stalled (timed out, unreachable or rate limited), so the
    /// caller can stop sending to it for now.
    async fn deliver(&self, item: outbox::OutboxItem, now: DateTime<Utc>) -> DbResult<bool> {
        let notification = Notification {
            check_id: item.flip.check_id,
            check_name: item.check_name.clone(),
            status: item.flip.to,
            previous: item.flip.from,
            at: item.flip.at,
            last_ping_at: item.last_ping_at,
            reason: item.flip.reason.clone(),
            url: Some(format!(
                "{}/checks/{}",
                self.base_url.trim_end_matches('/'),
                item.flip.check_id
            )),
            is_test: false,
            detail: item.detail.clone(),
            tz: self.tz,
        };
        let result =
            match build_notifier(item.channel.kind, &item.channel.config, self.target_policy) {
                Ok(notifier) => {
                    tokio::time::timeout(SEND_TIMEOUT, notifier.send(&self.http, &notification))
                        .await
                        .unwrap_or(Err(NotifyError::Timeout))
                }
                Err(e) => Err(e),
            };
        // Stamp the result with when the send finished, not when the batch
        // started: a batch can take a while (16 sends at a time, each up to
        // SEND_TIMEOUT), and a backoff counted from the start would make late
        // rows due again at once and burn their attempts in minutes.
        // (`max`: never earlier than the `now` the batch was picked for.)
        let now = self.clock.now().max(now);
        let attempts = item.attempts + 1;
        // A channel that timed out, could not be reached or rate limited us
        // is paused: until its `Retry-After`, or for the first backoff step.
        let pause = match &result {
            Err(NotifyError::RateLimited { retry_after }) => {
                Some(rate_limit_wait(*retry_after, item.attempts))
            }
            Err(NotifyError::Timeout | NotifyError::Http(_)) => Some(backoff(1)),
            // A blocked target is a configuration problem of this channel,
            // not an endpoint that is struggling: no pause, and the row
            // spends an attempt like any other failure, so it ends up
            // `failed` with the guard's message instead of retrying forever.
            _ => None,
        };
        if let Some(pause) = pause {
            let until = now + chrono::Duration::from_std(pause).unwrap_or_default();
            self.pauses.pause(item.channel.id, until);
        }
        // A 429 spends no attempt, so the attempt count alone would let a
        // row that is always rate limited stay pending forever, holding back
        // every newer alert for its (check, channel). Age bounds it too. The
        // age counts from the flip: its outbox rows are written in the same
        // transaction and first due at that same time, so it is when the
        // alert was queued (the outbox has no creation time of its own).
        let age = now - item.flip.at;
        let expired = age.to_std().is_ok_and(|age| age > retry_budget());
        let rate_limited = matches!(result, Err(NotifyError::RateLimited { .. }));
        match result {
            Ok(()) => {
                outbox::mark_sent(&self.pool, item.id, now).await?;
                add(&self.metrics.notifications_sent_total, 1);
                tracing::info!(channel = %item.channel.name, check = %item.check_name, "notification sent");
            }
            // Checked after a try, not before: a row that is late only because
            // ferroping was down still gets one chance to go out.
            Err(e) if expired => {
                let spent = if rate_limited {
                    item.attempts
                } else {
                    attempts
                };
                let err = format!("gave up after retrying for {} h: {e}", age.num_hours());
                outbox::mark_failed(&self.pool, item.id, spent, &err, now).await?;
                add(&self.metrics.notifications_failed_total, 1);
                tracing::error!(channel = %item.channel.name, error = %err, "notification failed permanently");
            }
            // Checked before the attempt count: a 429 spends no attempt.
            Err(e @ NotifyError::RateLimited { retry_after }) => {
                let wait = rate_limit_wait(retry_after, item.attempts);
                let next = now + chrono::Duration::from_std(wait).unwrap_or_default();
                outbox::mark_retry(
                    &self.pool,
                    item.id,
                    item.attempts,
                    next,
                    &e.to_string(),
                    now,
                )
                .await?;
                add(&self.metrics.notifications_retried_total, 1);
                tracing::warn!(channel = %item.channel.name, wait_secs = wait.as_secs(), "notification rate limited, will retry");
            }
            Err(e) if attempts >= MAX_ATTEMPTS => {
                outbox::mark_failed(&self.pool, item.id, attempts, &e.to_string(), now).await?;
                add(&self.metrics.notifications_failed_total, 1);
                tracing::error!(channel = %item.channel.name, error = %e, "notification failed permanently");
            }
            Err(e) => {
                let next = now + chrono::Duration::from_std(backoff(attempts)).unwrap_or_default();
                outbox::mark_retry(&self.pool, item.id, attempts, next, &e.to_string(), now)
                    .await?;
                add(&self.metrics.notifications_retried_total, 1);
                tracing::warn!(channel = %item.channel.name, error = %e, attempts, "notification failed, will retry");
            }
        }
        Ok(pause.is_some())
    }
}

/// Run the dispatcher until the task is aborted.
pub fn spawn_dispatcher(d: Dispatcher, wake: Arc<Notify>, clock: Arc<dyn Clock>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let now = clock.now();
            match d.run_once(now).await {
                // Something was attempted, so look again at once: more rows
                // may be due (the pass was capped), or a Down that was just
                // sent let the Up behind it through. Every attempted row was
                // sent, failed or moved to a later time, so this ends.
                Ok(n) if n > 0 => continue,
                Ok(_) => {}
                Err(e) => tracing::error!(error = %e, "dispatcher database error"),
            }
            // On a database error, log it and sleep the idle maximum: the
            // next loop (or a writer wake-up) tries again.
            let next = d
                .next_wake(now)
                .await
                .inspect_err(
                    |e| tracing::warn!(error = %e, "dispatcher: reading the next due time failed"),
                )
                .ok()
                .flatten();
            let sleep = next
                .map(|t| (t - clock.now()).to_std().unwrap_or_default())
                .unwrap_or(MAX_IDLE)
                .min(MAX_IDLE);
            tokio::select! {
                _ = wake.notified() => {}
                _ = tokio::time::sleep(sleep) => {}
            }
        }
    })
}
