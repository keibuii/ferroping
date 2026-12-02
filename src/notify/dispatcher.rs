//! The dispatcher task: delivers rows of the `outbox` table.
//!
//! It wakes up when the writer commits new outbox rows (`Notify`) or when the
//! next retry is due, sends every due row (several at once), and records the result. Failed sends
//! are retried with exponential backoff (10 s, 30 s, 90 s, 270 s); after 5
//! attempts the row is marked `failed`. Because rows live in SQLite, pending
//! notifications survive restarts.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use super::{Notification, NotifyError, build_notifier};
use crate::clock::Clock;
use crate::db::{DbResult, outbox};
use crate::metrics::{Metrics, add};

pub const MAX_ATTEMPTS: i64 = 5;
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const BATCH: u32 = 100;
/// Notifications in flight at once.
const CONCURRENCY: usize = 16;
const MAX_IDLE: Duration = Duration::from_secs(60);

/// Wait before the next attempt after `attempts` failures: 10 s × 3^(attempts − 1).
pub fn backoff(attempts: i64) -> Duration {
    let exp = u32::try_from(attempts.saturating_sub(1))
        .unwrap_or(0)
        .min(10);
    Duration::from_secs(10 * 3u64.pow(exp))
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
}

impl Dispatcher {
    /// Send every row due at `now`. Returns how many were attempted.
    ///
    /// Rows are sent concurrently (at most [`CONCURRENCY`] at a time), so one
    /// slow or unreachable endpoint cannot hold up every other alert. Each row
    /// is still marked on its own, so delivery stays at-least-once.
    pub async fn run_once(&self, now: DateTime<Utc>) -> DbResult<usize> {
        let items = outbox::due(&self.pool, now, BATCH).await?;
        let n = items.len();
        let limit = Arc::new(Semaphore::new(CONCURRENCY));
        let mut sends = JoinSet::new();
        for item in items {
            let item = match item {
                Ok(item) => item,
                Err(bad) => {
                    // Retrying cannot fix a row that does not decode, so fail
                    // it for good; the rows behind it still get sent.
                    outbox::mark_failed(
                        &self.pool,
                        bad.id,
                        MAX_ATTEMPTS,
                        &format!("unreadable row: {}", bad.error),
                        self.clock.now().max(now),
                    )
                    .await?;
                    add(&self.metrics.notifications_failed_total, 1);
                    tracing::error!(outbox_id = bad.id, error = %bad.error, "outbox row unreadable, marked failed");
                    continue;
                }
            };
            // `Dispatcher` is cheap to clone (a pool, a client and Arcs).
            let (d, limit) = (self.clone(), limit.clone());
            sends.spawn(async move {
                let _slot = limit.acquire_owned().await;
                d.deliver(item, now).await
            });
        }
        // Wait for every send; report the first database error, if any.
        let mut first_err = None;
        while let Some(done) = sends.join_next().await {
            match done {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    first_err.get_or_insert(e);
                }
                Err(e) => tracing::error!(error = %e, "notification task panicked"),
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(n),
        }
    }

    /// Send one outbox row and record the result.
    async fn deliver(&self, item: outbox::OutboxItem, now: DateTime<Utc>) -> DbResult<()> {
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
        };
        let result = match build_notifier(item.channel.kind, &item.channel.config) {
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
        match result {
            Ok(()) => {
                outbox::mark_sent(&self.pool, item.id, now).await?;
                add(&self.metrics.notifications_sent_total, 1);
                tracing::info!(channel = %item.channel.name, check = %item.check_name, "notification sent");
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
                tracing::warn!(channel = %item.channel.name, error = %e, attempts, "notification failed, will retry");
            }
        }
        Ok(())
    }
}

/// Run the dispatcher until the task is aborted.
pub fn spawn_dispatcher(d: Dispatcher, wake: Arc<Notify>, clock: Arc<dyn Clock>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let now = clock.now();
            loop {
                match d.run_once(now).await {
                    Ok(n) if n as u32 == BATCH => continue, // more may be due
                    Ok(_) => break,
                    Err(e) => {
                        tracing::error!(error = %e, "dispatcher database error");
                        break;
                    }
                }
            }
            let next = outbox::next_due_at(&d.pool).await.ok().flatten();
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
