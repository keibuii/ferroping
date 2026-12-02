//! The writer task: the only place that writes pings, flips and runtime state.
//!
//! Ping handlers never wait for SQLite. They push a `WriteEvent` into a bounded
//! channel and return. This task drains the channel and commits many events in
//! one transaction ("group commit"), which is what makes tens of thousands of
//! pings per second possible on one CPU.
//!
//! Flips (status changes) are urgent: they force an immediate commit, and their
//! outbox rows are written in the same transaction, so a notification can't be
//! lost between "status changed" and "message queued".
//!
//! Rust concepts shown here:
//! - `tokio::sync::mpsc`: a multi-producer, single-consumer channel. Many request
//!   handlers send, one task receives. Ownership of each event moves into the
//!   channel — no sharing, no locks.
//! - `tokio::select!`: wait for whichever happens first (a new event or a timer).
//! - `JoinHandle`: a handle to await a spawned task's completion.
//! - `tokio::sync::watch`: a single value many tasks can observe. Shutdown sets
//!   the "drain" flag to `true`; the writer sees it even while other `Sender`s
//!   of its channel are still alive.
//! - `PoolConnection`: a connection checked out of the pool. The writer keeps
//!   one for its whole life, so its per-connection settings stay its own.
//! - `impl Acquire<'c>`: one function that accepts either a pool or a single
//!   connection (`merge_staged`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sqlx::pool::PoolConnection;
use sqlx::{Sqlite, SqlitePool};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::clock::Clock;
use crate::db::ts;
use crate::metrics::{Metrics, add};
use crate::model::{CheckId, Flip};
use crate::state::{PingRecord, RuntimeSnapshot};

/// Something the writer must persist.
#[derive(Debug, Clone)]
pub enum WriteEvent {
    Ping {
        record: PingRecord,
        snapshot: RuntimeSnapshot,
        flip: Option<Flip>,
    },
    /// A status change not caused by a ping (deadline missed, paused via API).
    Flip {
        flip: Flip,
        snapshot: RuntimeSnapshot,
    },
}

impl WriteEvent {
    /// Body bytes this event holds in the queue, as charged by the ping handler.
    fn body_len(&self) -> usize {
        match self {
            WriteEvent::Ping { record, .. } => record.body.len(),
            WriteEvent::Flip { .. } => 0,
        }
    }

    fn has_flip(&self) -> bool {
        matches!(
            self,
            WriteEvent::Flip { .. } | WriteEvent::Ping { flip: Some(_), .. }
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WriterConfig {
    /// Commit once this many events are buffered.
    pub batch_max: usize,
    /// …or once the oldest buffered event is this old.
    pub flush_interval: Duration,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct BatchStats {
    pub events: usize,
    pub pings: usize,
    pub flips: usize,
    pub outbox_rows: usize,
    pub elapsed: Duration,
}

async fn insert_flip(
    tx: &mut sqlx::SqliteConnection,
    flip: &Flip,
    stats: &mut BatchStats,
) -> Result<(), sqlx::Error> {
    let check_id = flip.check_id.to_string();
    let from = flip.from.as_str();
    let to = flip.to.as_str();
    let at = ts(flip.at);
    // `WHERE EXISTS`: the check may have been deleted while this event waited.
    let res = sqlx::query!(
        r#"INSERT INTO flips (check_id, from_status, to_status, at, reason)
           SELECT ?, ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM checks WHERE id = ?)"#,
        check_id,
        from,
        to,
        at,
        flip.reason,
        check_id
    )
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Ok(());
    }
    stats.flips += 1;
    if flip.should_notify() {
        let flip_id = res.last_insert_rowid();
        let n = sqlx::query!(
            r#"INSERT INTO outbox (flip_id, channel_id, next_attempt_at, updated_at)
               SELECT ?, channel_id, ?, ? FROM check_channels WHERE check_id = ?"#,
            flip_id,
            at,
            at,
            check_id
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        stats.outbox_rows += n as usize;
    }
    Ok(())
}

/// Rows per multi-row statement. 500 rows × 10 columns stays far below
/// SQLite's limit of 32 766 bound parameters.
const CHUNK_ROWS: usize = 500;

/// Insert many pings with one statement per chunk instead of one per ping.
///
/// sqlx runs SQLite on its own thread, so every statement is a round trip
/// between threads; per-ping statements made those round trips — not SQLite —
/// the writer's bottleneck. Rows for deleted checks are skipped.
async fn insert_pings(
    tx: &mut sqlx::SqliteConnection,
    records: &[&PingRecord],
) -> Result<u64, sqlx::Error> {
    let mut inserted = 0;
    for chunk in records.chunks(CHUNK_ROWS) {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO pings_new (check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms) \
             SELECT * FROM (SELECT (SELECT seq FROM checks WHERE id = v.column1) AS seq, \
             column2, column3, column4, column5, column6, column7, column8, column9, column10 FROM (",
        );
        qb.push_values(chunk, |mut row, r| {
            row.push_bind(r.check_id.to_string())
                .push_bind(r.kind.as_str())
                .push_bind(r.kind.exit_code().map(i64::from))
                .push_bind(r.rid.clone())
                .push_bind(ts(r.at))
                .push_bind(r.method.clone())
                .push_bind(r.remote_addr.clone())
                .push_bind(r.user_agent.clone())
                .push_bind(r.body.clone())
                .push_bind(r.duration_ms);
        });
        // A NULL seq means the check was deleted while the event waited.
        qb.push(") AS v) WHERE seq IS NOT NULL");
        inserted += qb.build().execute(&mut *tx).await?.rows_affected();
    }
    Ok(inserted)
}

/// Write the latest runtime snapshot of many checks with one
/// `UPDATE … FROM (VALUES …)` per chunk.
async fn update_runtimes(
    tx: &mut sqlx::SqliteConnection,
    snaps: &[&RuntimeSnapshot],
) -> Result<(), sqlx::Error> {
    for chunk in snaps.chunks(CHUNK_ROWS) {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "UPDATE checks SET status = v.column2, last_ping_at = v.column3, last_start_at = v.column4, \
             last_start_rid = v.column5, last_duration_ms = v.column6, n_pings = v.column7 FROM (",
        );
        qb.push_values(chunk, |mut row, s| {
            row.push_bind(s.check_id.to_string())
                .push_bind(s.status.as_str())
                .push_bind(s.last_ping_at.map(ts))
                .push_bind(s.last_start_at.map(ts))
                .push_bind(s.last_start_rid.clone())
                .push_bind(s.last_duration_ms)
                .push_bind(s.n_pings);
        });
        qb.push(") AS v WHERE checks.id = v.column1");
        qb.build().execute(&mut *tx).await?;
    }
    Ok(())
}

/// Move staged pings into `pings_main`, sorted by check so the index is
/// written page by page. Returns the number of rows moved.
///
/// Safe to call from any connection at any time: it is one transaction, and
/// SQLite runs write transactions one after another. The writer passes its own
/// connection; retention and tests pass the pool.
pub async fn merge_staged<'c>(
    conn: impl sqlx::Acquire<'c, Database = Sqlite>,
) -> Result<u64, sqlx::Error> {
    let mut tx = conn.begin().await?;
    let moved = sqlx::query(
        "INSERT INTO pings_main (id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
         SELECT id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms
         FROM pings_new ORDER BY check_seq, id",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM pings_new")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(moved)
}

/// Persist a batch of events in one transaction.
pub async fn write_batch(
    pool: &SqlitePool,
    events: &[WriteEvent],
) -> Result<BatchStats, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    write_batch_on(&mut conn, events).await
}

/// [`write_batch`] on a given connection.
///
/// Durability depends on what the batch carries. With WAL, `synchronous =
/// NORMAL` survives a crash of the process but not of the machine: on power
/// loss the last commits can roll back. That is acceptable for ping history,
/// but not for a status change and its queued alerts, so a batch with a flip
/// commits with `FULL` (one extra fsync; flips are rare). The setting belongs
/// to the connection, so it is set for every batch. The writer runs on its own
/// connection, so the toggle never leaks into the pool's other users.
async fn write_batch_on(
    conn: &mut sqlx::SqliteConnection,
    events: &[WriteEvent],
) -> Result<BatchStats, sqlx::Error> {
    let sync = if events.iter().any(WriteEvent::has_flip) {
        "PRAGMA synchronous = FULL"
    } else {
        "PRAGMA synchronous = NORMAL"
    };
    sqlx::query(sync).execute(&mut *conn).await?;
    let started = Instant::now();
    let mut stats = BatchStats {
        events: events.len(),
        ..Default::default()
    };
    // Only the latest snapshot per check matters.
    let mut latest: HashMap<CheckId, &RuntimeSnapshot> = HashMap::new();
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    // Pings are buffered and written in bulk; a flip first flushes the buffer
    // so row order (and therefore ids) still follows event order.
    let mut pending: Vec<&PingRecord> = Vec::with_capacity(events.len());
    for ev in events {
        match ev {
            WriteEvent::Ping {
                record,
                snapshot,
                flip,
            } => {
                pending.push(record);
                if let Some(f) = flip {
                    stats.pings += insert_pings(&mut tx, &pending).await? as usize;
                    pending.clear();
                    insert_flip(&mut tx, f, &mut stats).await?;
                }
                latest.insert(snapshot.check_id, snapshot);
            }
            WriteEvent::Flip { flip, snapshot } => {
                stats.pings += insert_pings(&mut tx, &pending).await? as usize;
                pending.clear();
                insert_flip(&mut tx, flip, &mut stats).await?;
                latest.insert(snapshot.check_id, snapshot);
            }
        }
    }
    stats.pings += insert_pings(&mut tx, &pending).await? as usize;
    let snaps: Vec<&RuntimeSnapshot> = latest.into_values().collect();
    update_runtimes(&mut tx, &snaps).await?;
    tx.commit().await?;
    stats.elapsed = started.elapsed();
    Ok(stats)
}

#[cfg(test)]
pub(crate) static WRITER_THREAD_STARTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Spawn the writer loop. It ends when `drain` is set to `true` (shutdown) or
/// when every `Sender` is gone; either way it first writes everything already
/// queued. If the `drain` sender is dropped without being set, only the channel
/// closing stops the writer.
///
/// On a multi-thread runtime (production) the loop gets its own OS thread with
/// a single-threaded runtime: it awaits SQLite ~20 times per batch, and on the
/// shared runtime every wake-up queued behind thousands of HTTP tasks, which
/// starved the writer under load. Its own thread gets a fair share of CPU from
/// the OS. On a current-thread runtime (tests, paused time) it stays inline.
pub fn spawn_writer(
    pool: SqlitePool,
    rx: mpsc::Receiver<WriteEvent>,
    cfg: WriterConfig,
    outbox_wake: Arc<Notify>,
    metrics: Arc<Metrics>,
    clock: Arc<dyn Clock>,
    drain: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let run = run_writer(pool, rx, cfg, outbox_wake, metrics, clock, drain);
    match tokio::runtime::Handle::current().runtime_flavor() {
        tokio::runtime::RuntimeFlavor::CurrentThread => tokio::spawn(run),
        _ => tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            WRITER_THREAD_STARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .thread_name("ferroping-writer")
                .build()
                .expect("building the writer runtime");
            rt.block_on(run);
        }),
    }
}

/// Merge staged pings after this many batches. Under full load that is about
/// every 1.5 s and 50 000 rows; at low load the staging table just stays small.
const MERGE_EVERY_BATCHES: u32 = 10;

/// A failed merge loses nothing (the rows stay staged and visible), so it is
/// only logged and counted; the next merge retries. Shared by the writer and
/// retention so both feed the same metrics.
pub(crate) async fn merge_or_warn<'c>(
    conn: impl sqlx::Acquire<'c, Database = Sqlite>,
    metrics: &Metrics,
) {
    match merge_staged(conn).await {
        Ok(_) => metrics.merge_failing.store(false, Ordering::Relaxed),
        Err(e) => {
            add(&metrics.merge_errors_total, 1);
            metrics.merge_failing.store(true, Ordering::Relaxed);
            tracing::warn!(error = %e, "merging staged pings failed; will retry");
        }
    }
}

/// Resolves once `drain` is `true`. If its sender is dropped without setting
/// it, never resolves: then only the channel closing stops the writer.
async fn drained(drain: &mut watch::Receiver<bool>) {
    if drain.wait_for(|d| *d).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Check one connection out of the pool for the writer's whole life, retrying
/// with backoff if the pool cannot give one (the database just opened, so this
/// should succeed at once). Gives up, returning `None`, as soon as `drain` is
/// set: then [`WriterDb`] tries once more when it actually has to write.
async fn acquire_dedicated(
    pool: &SqlitePool,
    drain: &mut watch::Receiver<bool>,
) -> Option<PoolConnection<Sqlite>> {
    let mut pause = RETRY_MIN;
    loop {
        tokio::select! {
            res = pool.acquire() => match res {
                Ok(conn) => return Some(conn),
                Err(e) => {
                    tracing::error!(error = %e, "writer cannot get a database connection; will retry");
                }
            },
            _ = drained(drain) => return None,
        }
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            _ = drained(drain) => return None,
        }
        pause = (pause * 2).min(RETRY_MAX);
    }
}

/// After this many failed batches in a row, the writer replaces its
/// connection, in case the connection itself is what is broken.
const RECONNECT_AFTER_FAILURES: u32 = 5;

/// True for errors that mean the connection, not the SQL, is broken.
fn is_connection_error(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Io(_) | sqlx::Error::WorkerCrashed)
}

/// The writer's side of the database: its dedicated connection and what it
/// needs to report on batches.
struct WriterDb {
    pool: SqlitePool,
    /// `None` after a broken connection was dropped, or if none could be had
    /// at startup; the next batch acquires a fresh one.
    conn: Option<PoolConnection<Sqlite>>,
    /// Failed batches since the last success or reconnect.
    failures: u32,
    /// When the first batch failed after shutdown began. One budget for the
    /// whole drain, not a fresh one per batch.
    shutdown_failing_since: Option<tokio::time::Instant>,
    wake: Arc<Notify>,
    metrics: Arc<Metrics>,
    clock: Arc<dyn Clock>,
}

impl WriterDb {
    /// Write `buf` as one batch. On success the buffer is emptied and `true`
    /// returned; on failure it is left untouched for the caller to retry,
    /// because dropping it could drop a flip and with it an alert.
    async fn flush(&mut self, buf: &mut Vec<WriteEvent>) -> bool {
        let n = buf.len() as u64;
        let res = match self.conn.as_mut() {
            Some(conn) => write_batch_on(conn, buf).await,
            // Bounded, so a shutdown budget still means something.
            None => match tokio::time::timeout(RETRY_MAX, self.pool.acquire()).await {
                Ok(Ok(conn)) => write_batch_on(self.conn.insert(conn), buf).await,
                Ok(Err(e)) => Err(e),
                Err(_) => Err(sqlx::Error::PoolTimedOut),
            },
        };
        let (metrics, clock) = (&*self.metrics, &*self.clock);
        match res {
            Ok(stats) => {
                buf.clear();
                self.failures = 0;
                // The first success after a failure ends the impairment. Pings
                // were refused (503) until now, so DOWN flips are held for one
                // grace period from *this* moment, not from the first failure.
                if metrics.writer_failing.swap(false, Ordering::Relaxed) {
                    metrics.note_impaired(clock.now());
                }
                add(&metrics.writer_batches_total, 1);
                metrics
                    .writer_last_batch_secs
                    .store(clock.now().timestamp(), Ordering::Relaxed);
                add(&metrics.writer_events_total, n);
                add(
                    &metrics.writer_batch_micros_sum,
                    stats.elapsed.as_micros() as u64,
                );
                if stats.outbox_rows > 0 {
                    self.wake.notify_one();
                }
                true
            }
            Err(e) => {
                add(&metrics.writer_errors_total, 1);
                metrics.writer_failing.store(true, Ordering::Relaxed);
                metrics.note_impaired(clock.now());
                tracing::error!(error = %e, events = n, "writer batch failed; will retry");
                self.failures += 1;
                if self.failures >= RECONNECT_AFTER_FAILURES || is_connection_error(&e) {
                    self.failures = 0;
                    if let Some(mut conn) = self.conn.take() {
                        // Do not hand a possibly broken connection back to
                        // the pool; close it and let the next batch open one.
                        conn.close_on_drop();
                        tracing::warn!("writer replacing its database connection");
                    }
                }
                false
            }
        }
    }

    /// Flush `buf`, retrying with backoff until it succeeds. New events wait
    /// in the bounded channel meanwhile, so callers see 503s instead of silent
    /// data loss. `stopping` says whether shutdown has begun; then a failing
    /// database is given [`SHUTDOWN_RETRY_BUDGET`] in total, after which the
    /// events are dropped so shutdown cannot hang forever on a broken disk.
    ///
    /// A failed batch's transaction is rolled back before the pause, so the
    /// writer never holds SQLite's write lock while it waits.
    async fn flush_until_written(
        &mut self,
        buf: &mut Vec<WriteEvent>,
        stopping: impl Fn() -> bool,
    ) {
        let mut pause = RETRY_MIN;
        while !self.flush(buf).await {
            if stopping() {
                let since = *self
                    .shutdown_failing_since
                    .get_or_insert_with(tokio::time::Instant::now);
                if since.elapsed() >= SHUTDOWN_RETRY_BUDGET {
                    tracing::error!(
                        events = buf.len(),
                        "shutting down with a failing database: events lost"
                    );
                    buf.clear();
                    return;
                }
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(RETRY_MAX);
        }
    }

    async fn merge(&mut self) {
        match self.conn.as_mut() {
            Some(conn) => merge_or_warn(&mut **conn, &self.metrics).await,
            None => merge_or_warn(&self.pool, &self.metrics).await,
        }
    }

    /// Release the dedicated connection now rather than on drop: a drop would
    /// hand it back from a runtime that is about to stop.
    async fn close(mut self) {
        if let Some(conn) = self.conn.take()
            && let Err(e) = conn.close().await
        {
            tracing::warn!(error = %e, "closing the writer's connection failed");
        }
    }
}

async fn run_writer(
    pool: SqlitePool,
    mut rx: mpsc::Receiver<WriteEvent>,
    cfg: WriterConfig,
    outbox_wake: Arc<Notify>,
    metrics: Arc<Metrics>,
    clock: Arc<dyn Clock>,
    mut drain: watch::Receiver<bool>,
) {
    // Acquired here, inside whichever runtime runs the writer (its own thread
    // in production, the test runtime otherwise), and closed below before the
    // task ends, so shutdown can then close the pool without waiting for it.
    let conn = acquire_dedicated(&pool, &mut drain).await;
    let mut db = WriterDb {
        pool,
        conn,
        failures: 0,
        shutdown_failing_since: None,
        wake: outbox_wake,
        metrics: metrics.clone(),
        clock,
    };
    let mut buf: Vec<WriteEvent> = Vec::with_capacity(cfg.batch_max.min(10_000));
    let mut stop = false;
    let mut since_merge = 0u32;
    while !stop {
        // Wait (without a timer) for the first event of the next batch.
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => {
                    metrics.release_queued_bytes(ev.body_len());
                    buf.push(ev);
                }
                None => break,
            },
            _ = drained(&mut drain) => break,
        }
        let mut urgent = buf[0].has_flip();
        let flush_at = tokio::time::Instant::now() + cfg.flush_interval;
        while buf.len() < cfg.batch_max {
            // Take whatever is already queued without waiting.
            match rx.try_recv() {
                Ok(ev) => {
                    metrics.release_queued_bytes(ev.body_len());
                    urgent |= ev.has_flip();
                    buf.push(ev);
                    continue;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    stop = true;
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) if urgent => break,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(ev) => {
                        metrics.release_queued_bytes(ev.body_len());
                        urgent |= ev.has_flip();
                        buf.push(ev);
                    }
                    None => {
                        stop = true;
                        break;
                    }
                },
                _ = tokio::time::sleep_until(flush_at) => break,
                // Shutdown: stop waiting for more; this batch is written
                // below and the rest of the queue after the loop.
                _ = drained(&mut drain) => {
                    stop = true;
                    break;
                }
            }
        }
        db.flush_until_written(&mut buf, || rx.is_closed() || *drain.borrow())
            .await;
        since_merge += 1;
        if since_merge >= MERGE_EVERY_BATCHES {
            since_merge = 0;
            db.merge().await;
        }
    }
    // Refuse new events from here on: a ping handler's `try_reserve` now
    // fails (503 "shutting down") instead of queueing into a channel nobody
    // reads.
    rx.close();
    // Write everything still queued, in batches of the usual size. `recv`
    // (not `try_recv`) is what makes this complete: a handler that reserved
    // a slot before the close may still be about to send, and it has already
    // answered its client 2xx. `recv` returns `None` only once the queue is
    // empty *and* every reserved slot has been used or dropped.
    let mut open = true;
    while open {
        while buf.len() < cfg.batch_max {
            match rx.recv().await {
                Some(ev) => {
                    metrics.release_queued_bytes(ev.body_len());
                    buf.push(ev);
                }
                None => {
                    open = false;
                    break;
                }
            }
        }
        if !buf.is_empty() {
            // Each batch is retried like any other, so none is dropped half-way.
            db.flush_until_written(&mut buf, || true).await;
        }
    }
    db.merge().await;
    db.close().await;
    tracing::debug!("writer stopped");
}

/// First and longest pause between retries of a failed batch.
const RETRY_MIN: Duration = Duration::from_millis(50);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// Once shutdown has started (drain set or channel closed), give up on a
/// failing database after this long in total, so shutdown cannot hang forever
/// on a broken disk. It must stay below `app::WRITER_JOIN_TIMEOUT` (10 s, a
/// compile-time assertion there checks it): the writer's own give-up path
/// has to win, so it can close its connection and let the pool shut down
/// cleanly instead of `shutdown` timing out first.
pub(crate) const SHUTDOWN_RETRY_BUDGET: Duration = Duration::from_secs(8);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, channels, checks};
    use crate::model::{Check, Flip, PingKind, Status};
    use crate::schedule::period_secs;
    use crate::state::{PingRecord, RuntimeSnapshot};
    use chrono::{Duration as CDuration, TimeZone, Utc};
    use uuid::Uuid;

    fn t0() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    async fn make_check(pool: &SqlitePool, channels_n: usize) -> Check {
        let mut c = Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "c",
            period_secs(60),
            CDuration::seconds(10),
            t0(),
        );
        for i in 0..channels_n {
            let ch = channels::ChannelRow {
                id: Uuid::new_v4(),
                name: format!("ch{i}"),
                kind: channels::ChannelKind::Webhook,
                config: serde_json::json!({"url": "http://x.invalid"}),
                created_at: t0(),
            };
            channels::insert(pool, &ch).await.unwrap();
            c.channel_ids.push(ch.id);
        }
        checks::insert(pool, &c).await.unwrap();
        c
    }

    fn ping_event(c: &Check, n: i64) -> WriteEvent {
        let mut snap = RuntimeSnapshot::from(c);
        snap.n_pings = n;
        snap.status = Status::Up;
        snap.last_ping_at = Some(t0() + CDuration::seconds(n));
        WriteEvent::Ping {
            record: PingRecord {
                check_id: c.id,
                kind: PingKind::ExitCode(4),
                rid: Some("r".into()),
                at: t0() + CDuration::seconds(n),
                method: "POST".into(),
                remote_addr: Some("10.0.0.1".into()),
                user_agent: Some("curl".into()),
                body: "out".into(),
                duration_ms: Some(12),
            },
            snapshot: snap,
            flip: None,
        }
    }

    fn flip_event(c: &Check, from: Status, to: Status) -> WriteEvent {
        let mut snap = RuntimeSnapshot::from(c);
        snap.status = to;
        WriteEvent::Flip {
            flip: Flip {
                check_id: c.id,
                from,
                to,
                at: t0(),
                reason: "deadline missed".into(),
            },
            snapshot: snap,
        }
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Timing probe, not a correctness test:
    /// `cargo test --release --lib writer::tests::probe -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn probe_write_batch_speed_with_100k_checks() {
        // FP_PROBE_DB: an existing database (e.g. a copy of a benchmark one).
        let path = std::path::PathBuf::from(std::env::var("FP_PROBE_DB").expect("set FP_PROBE_DB"));
        let cache_mb =
            std::env::var("FP_PROBE_CACHE_MB").map_or(db::DEFAULT_CACHE_MB, |v| v.parse().unwrap());
        let pool = db::connect_tuned(&path, cache_mb).await.unwrap();
        if let Ok(sql) = std::env::var("FP_PROBE_SETUP") {
            for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
                sqlx::query(sqlx::AssertSqlSafe(stmt.to_string()))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
        let cs = checks::load_all(&pool).await.unwrap().checks;
        let mut n = 1_000_000i64;
        let mut total = std::time::Duration::ZERO;
        for round in 0..6 {
            let events: Vec<WriteEvent> = (0..5000)
                .map(|i| {
                    n += 1;
                    ping_event(&cs[(i * 7919 + round * 13) % cs.len()], n)
                })
                .collect();
            let started = std::time::Instant::now();
            write_batch(&pool, &events).await.unwrap();
            total += started.elapsed();
        }
        eprintln!("PROBE {:.0} events/s", 30_000.0 / total.as_secs_f64());
    }

    /// On a multi-thread runtime the writer gets its own OS thread so it is
    /// never queued behind HTTP tasks; it must still drain and stop on close.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writer_runs_on_dedicated_thread_in_multi_thread_runtime() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let (tx, rx) = mpsc::channel(100);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_secs(60)),
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            no_drain(),
        );
        for i in 0..10 {
            tx.send(ping_event(&c, i)).await.unwrap();
        }
        drop(tx);
        handle.await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 10);
        assert!(WRITER_THREAD_STARTS.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    /// A `WriterDb` on its own pool connection, as `run_writer` builds it.
    async fn writer_db(
        pool: &SqlitePool,
        metrics: Arc<Metrics>,
        clock: Arc<dyn Clock>,
    ) -> WriterDb {
        WriterDb {
            pool: pool.clone(),
            conn: Some(pool.acquire().await.unwrap()),
            failures: 0,
            shutdown_failing_since: None,
            wake: Arc::new(Notify::new()),
            metrics,
            clock,
        }
    }

    /// A failing batch marks the writer unhealthy (so /healthz can say so);
    /// the next successful batch clears it.
    #[tokio::test]
    async fn flush_failure_keeps_batch_and_success_clears_writer_failing() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let metrics = Arc::new(Metrics::default());
        let clock = Arc::new(crate::clock::JumpClock::new(Utc::now()));
        let mut wdb = writer_db(&pool, metrics.clone(), clock.clone()).await;
        let failing = || {
            metrics
                .writer_failing
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        sqlx::query("ALTER TABLE pings_new RENAME TO pings_gone")
            .execute(&pool)
            .await
            .unwrap();
        let mut buf = vec![ping_event(&c, 1)];
        let failed_at = clock.now().timestamp_millis();
        assert!(!wdb.flush(&mut buf).await);
        assert!(failing());
        assert_eq!(buf.len(), 1, "a failed batch is kept for the retry");
        assert!(
            metrics.impaired_at().timestamp_millis() >= failed_at,
            "a failure is an impairment"
        );
        clock.jump(CDuration::hours(1));
        let recovered_at = clock.now().timestamp_millis();
        sqlx::query("ALTER TABLE pings_gone RENAME TO pings_new")
            .execute(&pool)
            .await
            .unwrap();
        assert!(wdb.flush(&mut buf).await);
        assert!(!failing());
        assert!(buf.is_empty());
        assert!(
            metrics.impaired_at().timestamp_millis() >= recovered_at,
            "recovery restarts the hold"
        );
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 1);
        // Later successes are not impairments.
        clock.jump(CDuration::hours(1));
        let mut buf = vec![ping_event(&c, 2)];
        assert!(wdb.flush(&mut buf).await);
        assert!(metrics.impaired_at() < clock.now() - CDuration::minutes(30));
    }

    /// After `RECONNECT_AFTER_FAILURES` failed batches in a row the writer
    /// drops its connection, and the next batch runs on a fresh one.
    #[tokio::test]
    async fn repeated_failures_replace_the_writer_connection() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let mut wdb = writer_db(
            &pool,
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
        )
        .await;
        sqlx::query("ALTER TABLE pings_new RENAME TO pings_gone")
            .execute(&pool)
            .await
            .unwrap();
        let mut buf = vec![ping_event(&c, 1)];
        for _ in 1..RECONNECT_AFTER_FAILURES {
            assert!(!wdb.flush(&mut buf).await);
            assert!(wdb.conn.is_some(), "kept until the threshold");
        }
        assert!(!wdb.flush(&mut buf).await);
        assert!(wdb.conn.is_none(), "dropped at the threshold");
        sqlx::query("ALTER TABLE pings_gone RENAME TO pings_new")
            .execute(&pool)
            .await
            .unwrap();
        assert!(wdb.flush(&mut buf).await, "a fresh connection writes");
        assert!(wdb.conn.is_some());
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 1);
    }

    /// The shutdown budget is shared by every batch of the drain: once it is
    /// spent, a later batch is not retried for another full budget.
    #[tokio::test]
    async fn the_shutdown_budget_is_shared_across_batches() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let metrics = Arc::new(Metrics::default());
        let mut wdb = writer_db(&pool, metrics.clone(), Arc::new(crate::clock::SystemClock)).await;
        let errors = || metrics.writer_errors_total.load(Ordering::Relaxed);
        sqlx::query("ALTER TABLE pings_new RENAME TO pings_gone")
            .execute(&pool)
            .await
            .unwrap();
        // Paused (auto-advancing) time from here: the 8 s budget passes at
        // once. Not from the start: pool setup must not see time jump.
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let mut buf = vec![ping_event(&c, 1)];
        wdb.flush_until_written(&mut buf, || true).await;
        assert!(buf.is_empty(), "given up after the budget");
        assert!(started.elapsed() >= SHUTDOWN_RETRY_BUDGET);
        assert!(errors() > 1, "retried within the budget");
        // A later batch of the same drain gets one attempt, not a new budget.
        let before = errors();
        let mut buf = vec![ping_event(&c, 2)];
        wdb.flush_until_written(&mut buf, || true).await;
        assert!(buf.is_empty());
        assert_eq!(errors(), before + 1, "the second batch got a fresh budget");
    }

    /// A flip whose batch fails is retried until the database recovers, and
    /// lands exactly once — so its alert is never lost.
    #[tokio::test]
    async fn failed_flip_batch_is_retried_not_dropped() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        sqlx::query("ALTER TABLE flips RENAME TO flips_gone")
            .execute(&pool)
            .await
            .unwrap();
        let metrics = Arc::new(Metrics::default());
        let (tx, rx) = mpsc::channel(100);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_millis(10)),
            Arc::new(Notify::new()),
            metrics.clone(),
            Arc::new(crate::clock::SystemClock),
            no_drain(),
        );
        tx.send(flip_event(&c, Status::Up, Status::Down))
            .await
            .unwrap();
        let failing = || {
            metrics
                .writer_failing
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        for _ in 0..200 {
            if failing() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(failing(), "writer reports the failure");
        tokio::time::sleep(Duration::from_millis(300)).await; // a few retries
        sqlx::query("ALTER TABLE flips_gone RENAME TO flips")
            .execute(&pool)
            .await
            .unwrap();
        for _ in 0..500 {
            if count(&pool, "SELECT COUNT(*) FROM outbox").await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 1);
        assert!(!failing());
        drop(tx);
        handle.await.unwrap();
    }

    /// A batch bigger than one multi-row statement, with a flip and a deleted
    /// check in the middle: everything lands, in event order, with the last
    /// snapshot per check.
    #[tokio::test]
    async fn large_batch_spans_chunks_and_keeps_order() {
        let (pool, _d) = db::tests::test_pool().await;
        let mut cs = Vec::new();
        for _ in 0..700 {
            cs.push(make_check(&pool, 0).await);
        }
        let gone = make_check(&pool, 0).await;
        checks::delete(&pool, gone.id).await.unwrap();
        let mut events = Vec::new();
        for n in 1..=1300i64 {
            let c = &cs[(n as usize) % cs.len()];
            let mut ev = ping_event(c, n);
            if let WriteEvent::Ping { record, .. } = &mut ev {
                record.body = n.to_string();
            }
            events.push(ev);
            if n == 650 {
                events.push(flip_event(&cs[0], Status::Up, Status::Down));
                events.push(ping_event(&gone, n));
            }
        }
        let stats = write_batch(&pool, &events).await.unwrap();
        assert_eq!(stats.pings, 1300);
        assert_eq!(stats.flips, 1);
        let bodies: Vec<String> = sqlx::query_scalar("SELECT body FROM pings ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        let expected: Vec<String> = (1..=1300).map(|n| n.to_string()).collect();
        assert_eq!(bodies, expected);
        // The flip sits between ping 650 and ping 651.
        let flip_at: String = sqlx::query_scalar(
            "SELECT p.body FROM pings p WHERE p.id < (SELECT MIN(id) FROM pings WHERE body = '651') ORDER BY p.id DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(flip_at, "650");
        // Check 1 got pings 1, 701 — its stored snapshot is the last one.
        let c1 = checks::get(&pool, cs[1].id).await.unwrap().unwrap();
        assert_eq!(c1.n_pings, 701);
        assert_eq!(c1.last_ping_at, Some(t0() + CDuration::seconds(701)));
        assert_eq!(c1.status, Status::Up);
        for c in &cs {
            let got = checks::get(&pool, c.id).await.unwrap().unwrap();
            assert!(got.n_pings > 0, "every check got its snapshot");
        }
    }

    /// A failing merge is counted and flags `merge_failing`; the next good one clears it.
    #[tokio::test]
    async fn merge_or_warn_counts_failures_and_recovers() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = make_check(&pool, 0).await;
        write_batch(&pool, &[ping_event(&a, 1)]).await.unwrap();
        sqlx::query("CREATE TRIGGER no_merge BEFORE INSERT ON pings_main BEGIN SELECT RAISE(ABORT, 'x'); END")
            .execute(&pool)
            .await
            .unwrap();
        let metrics = Metrics::default();
        merge_or_warn(&pool, &metrics).await;
        assert_eq!(metrics.merge_errors_total.load(Ordering::Relaxed), 1);
        assert!(metrics.merge_failing.load(Ordering::Relaxed));
        sqlx::query("DROP TRIGGER no_merge")
            .execute(&pool)
            .await
            .unwrap();
        merge_or_warn(&pool, &metrics).await;
        assert_eq!(metrics.merge_errors_total.load(Ordering::Relaxed), 1);
        assert!(!metrics.merge_failing.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn pings_are_staged_then_merged_in_order() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = make_check(&pool, 0).await;
        let evs: Vec<_> = (1..=3).map(|n| ping_event(&a, n)).collect();
        write_batch(&pool, &evs).await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 3);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 0);
        assert_eq!(merge_staged(&pool).await.unwrap(), 3);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 3);
        // New pings after a merge still sort after the merged ones.
        let evs: Vec<_> = (4..=5).map(|n| ping_event(&a, n)).collect();
        write_batch(&pool, &evs).await.unwrap();
        let got = db::pings::list_for_check(&pool, a.id, 10).await.unwrap();
        let secs: Vec<i64> = got.iter().map(|p| (p.at - t0()).num_seconds()).collect();
        assert_eq!(secs, vec![5, 4, 3, 2, 1]);
        assert_eq!(
            count(&pool, "SELECT COUNT(DISTINCT id) FROM pings").await,
            5
        );
    }

    /// A batch carrying a flip commits with `synchronous = FULL`, so the flip
    /// and its alerts survive power loss (NORMAL only survives a process
    /// crash). Ping-only batches stay on the faster NORMAL.
    #[tokio::test]
    async fn flip_batches_commit_with_full_sync() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        let mut conn = pool.acquire().await.unwrap();
        async fn sync(conn: &mut sqlx::SqliteConnection) -> i64 {
            sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(conn)
                .await
                .unwrap()
        }
        write_batch_on(&mut conn, &[flip_event(&c, Status::Up, Status::Down)])
            .await
            .unwrap();
        assert_eq!(sync(&mut conn).await, 2, "FULL after a flip batch");
        write_batch_on(&mut conn, &[ping_event(&c, 1)])
            .await
            .unwrap();
        assert_eq!(sync(&mut conn).await, 1, "NORMAL after a ping-only batch");
    }

    #[tokio::test]
    async fn writer_leaves_nothing_staged_after_shutdown() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = make_check(&pool, 0).await;
        let (tx, rx) = mpsc::channel(100);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_millis(5)),
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            no_drain(),
        );
        for n in 1..=30 {
            tx.send(ping_event(&a, n)).await.unwrap();
        }
        drop(tx);
        handle.await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 30);
    }

    #[tokio::test]
    async fn batch_writes_pings_and_coalesces_snapshots() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = make_check(&pool, 0).await;
        let b = make_check(&pool, 0).await;
        let events = vec![
            ping_event(&a, 1),
            ping_event(&a, 2),
            ping_event(&a, 3),
            ping_event(&b, 1),
        ];
        let stats = write_batch(&pool, &events).await.unwrap();
        assert_eq!(stats.pings, 4);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 4);
        let got = checks::get(&pool, a.id).await.unwrap().unwrap();
        assert_eq!(got.n_pings, 3);
        assert_eq!(got.status, Status::Up);
        assert_eq!(got.last_ping_at, Some(t0() + CDuration::seconds(3)));
        let stored = db::pings::list_for_check(&pool, a.id, 1).await.unwrap();
        assert_eq!(stored[0].kind, PingKind::ExitCode(4));
        assert_eq!(stored[0].duration_ms, Some(12));
        assert_eq!(stored[0].remote_addr.as_deref(), Some("10.0.0.1"));
    }

    #[tokio::test]
    async fn flip_writes_flip_row_and_outbox_per_linked_channel() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 2).await;
        let stats = write_batch(&pool, &[flip_event(&c, Status::Up, Status::Down)])
            .await
            .unwrap();
        assert_eq!((stats.flips, stats.outbox_rows), (1, 2));
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        let due = db::outbox::due(&pool, t0(), 10, 10, |_| false)
            .await
            .unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(
            checks::get(&pool, c.id).await.unwrap().unwrap().status,
            Status::Down
        );
    }

    /// The outbox row carries the flip's own time, not a fresh wall-clock read.
    #[tokio::test]
    async fn outbox_updated_at_is_the_flip_time() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        let ev = flip_event(&c, Status::Up, Status::Down);
        write_batch(&pool, &[ev]).await.unwrap();
        let (flip_at, updated): (String, String) = sqlx::query_as(
            "SELECT f.at, o.updated_at FROM outbox o JOIN flips f ON f.id = o.flip_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(updated, flip_at);
    }

    #[tokio::test]
    async fn non_notifying_flip_writes_no_outbox() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        write_batch(&pool, &[flip_event(&c, Status::New, Status::Up)])
            .await
            .unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
    }

    #[tokio::test]
    async fn deleted_check_does_not_abort_batch() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = make_check(&pool, 1).await;
        let b = make_check(&pool, 0).await;
        checks::delete(&pool, a.id).await.unwrap();
        let events = vec![
            ping_event(&a, 1),
            flip_event(&a, Status::Up, Status::Down),
            ping_event(&b, 1),
        ];
        write_batch(&pool, &events).await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
        assert!(checks::get(&pool, a.id).await.unwrap().is_none());
    }

    /// Drain with a `Sender` still alive: the writer stops waiting, writes the
    /// batch it was filling and everything still queued (in several batches),
    /// merges, and from then on the channel refuses new events.
    #[tokio::test]
    async fn drain_writes_everything_queued_and_closes_the_channel() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        let (tx, rx) = mpsc::channel(100);
        let (drain, drain_rx) = watch::channel(false);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            WriterConfig {
                batch_max: 7, // the 40 queued events need several batches
                flush_interval: Duration::from_secs(60),
            },
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            drain_rx,
        );
        for n in 1..=40 {
            tx.send(ping_event(&c, n)).await.unwrap();
        }
        drain.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("writer stops on drain")
            .unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 40);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 0);
        assert!(matches!(
            tx.try_reserve(),
            Err(mpsc::error::TrySendError::Closed(()))
        ));
    }

    /// A handler that reserved its slot before the drain, and sends only
    /// after the channel was closed, has already answered 2xx: its event must
    /// still be written.
    #[tokio::test]
    async fn drain_waits_for_slots_reserved_before_the_close() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let (tx, rx) = mpsc::channel(100);
        let (drain, drain_rx) = watch::channel(false);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_secs(60)),
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            drain_rx,
        );
        let late = tx.clone();
        let permit = late.reserve().await.unwrap();
        drain.send(true).unwrap();
        for _ in 0..200 {
            if tx.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(tx.is_closed(), "the writer closed the channel");
        tokio::time::sleep(Duration::from_millis(50)).await; // let it try to finish
        permit.send(ping_event(&c, 1));
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("writer stops once the slot is used")
            .unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 1);
    }

    /// The writer toggles `synchronous` on its own connection only: every
    /// connection the rest of the app can get stays on NORMAL.
    #[tokio::test]
    async fn full_sync_stays_on_the_writer_connection() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        let (tx, rx) = mpsc::channel(100);
        let (drain, drain_rx) = watch::channel(false);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_millis(5)),
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            drain_rx,
        );
        tx.send(flip_event(&c, Status::Up, Status::Down))
            .await
            .unwrap();
        for _ in 0..200 {
            if count(&pool, "SELECT COUNT(*) FROM flips").await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        // Hold every shared connection at once, so each one is inspected.
        let mut conns = Vec::new();
        for _ in 0..db::SHARED_CONNECTIONS {
            conns.push(pool.acquire().await.unwrap());
        }
        for conn in &mut conns {
            let sync: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut **conn)
                .await
                .unwrap();
            assert_eq!(sync, 1, "a shared connection was left on FULL");
        }
        drop(conns);
        drain.send(true).unwrap();
        handle.await.unwrap();
    }

    /// A drain flag nobody will set: these writers stop when the channel closes.
    fn no_drain() -> watch::Receiver<bool> {
        watch::channel(false).1
    }

    fn cfg(flush: Duration) -> WriterConfig {
        WriterConfig {
            batch_max: 5_000,
            flush_interval: flush,
        }
    }

    #[tokio::test]
    async fn writer_flushes_on_channel_close() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 0).await;
        let (tx, rx) = mpsc::channel(100);
        let handle = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_secs(60)),
            Arc::new(Notify::new()),
            Arc::new(Metrics::default()),
            Arc::new(crate::clock::SystemClock),
            no_drain(),
        );
        for i in 0..10 {
            tx.send(ping_event(&c, i)).await.unwrap();
        }
        drop(tx);
        handle.await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 10);
    }

    #[tokio::test]
    async fn writer_flushes_flip_without_waiting_interval() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        let (tx, rx) = mpsc::channel(100);
        let wake = Arc::new(Notify::new());
        let metrics = Arc::new(Metrics::default());
        let _h = spawn_writer(
            pool.clone(),
            rx,
            cfg(Duration::from_secs(10)),
            wake.clone(),
            metrics.clone(),
            Arc::new(crate::clock::SystemClock),
            no_drain(),
        );
        tx.send(flip_event(&c, Status::Up, Status::Down))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_millis(500), wake.notified())
            .await
            .expect("outbox wake");
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        assert_eq!(
            metrics
                .writer_batches_total
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }
}
