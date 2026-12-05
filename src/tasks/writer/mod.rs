//! The writer task: the only place that writes pings, flips and runtime state.
//!
//! Ping handlers never wait for SQLite. They push a `WriteEvent` into a bounded
//! channel and return. This task drains the channel and commits many events in
//! one transaction ("group commit"), which is what makes tens of thousands of
//! pings per second possible on one CPU.
//!
//! Flips (status changes) are urgent: a flip makes the batch being built commit
//! now instead of waiting for the flush timer (if a merge of staged pings is in
//! progress, about half a second at full load, the commit waits for it). Their
//! outbox rows are written in the same transaction, so a committed flip always
//! has its notifications queued.
//!
//! Every few batches (and on shutdown) the writer merges staged pings into
//! `pings_main`, which also trims each pinged check to its newest
//! `pings_kept_per_check`: ping history is trimmed here, not by retention.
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
//!   one for its whole life, so its per-connection settings stay its own (the
//!   merge, `merge_or_warn` → `db::pings::merge_staged`, runs on it too).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sqlx::pool::PoolConnection;
use sqlx::{Sqlite, SqlitePool};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::common::clock::Clock;
use crate::common::metrics::{Metrics, add};
use crate::db::pings::{addr_to_blob, kind_code, merge_staged, method_code, ms};
use crate::db::ts;
use crate::domain::model::{CheckId, Flip};
use crate::domain::state::{PingRecord, RuntimeSnapshot};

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
    /// Pings kept per check (`pings_kept_per_check`): each merge trims to it.
    pub pings_kept: u32,
    /// SQLite page cache of the writer's own connection, in MiB
    /// (`writer_cache_mb`). See [`acquire_writer_conn`].
    pub cache_mb: u32,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct BatchStats {
    pub events: usize,
    pub pings: usize,
    pub flips: usize,
    pub outbox_rows: usize,
    pub elapsed: Duration,
}

/// Insert a flip and queue its notifications. `detail` is the end of the
/// failing ping's body, kept for the alert (`notify::excerpt`).
async fn insert_flip(
    tx: &mut sqlx::SqliteConnection,
    flip: &Flip,
    detail: Option<&str>,
    stats: &mut BatchStats,
) -> Result<(), sqlx::Error> {
    let check_id = flip.check_id.to_string();
    let from = flip.from.as_str();
    let to = flip.to.as_str();
    let at = ts(flip.at);
    // `WHERE EXISTS`: the check may have been deleted while this event waited.
    let res = sqlx::query!(
        r#"INSERT INTO flips (check_id, from_status, to_status, at, reason, detail)
           SELECT ?, ?, ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM checks WHERE id = ?)"#,
        check_id,
        from,
        to,
        at,
        flip.reason,
        detail,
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

/// Rows per multi-row statement. 500 rows × 12 columns stays far below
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
        // Encode first: the method is the only field that can fail, and the
        // `push_values` closure below cannot return an error. `http/ping.rs`
        // accepts only GET, HEAD and POST, so a failure means a bug upstream.
        // That one ping is logged and skipped, never the whole batch: a failed
        // batch is retried forever, which would stop ingestion for everyone.
        let rows: Vec<(&PingRecord, i64)> = chunk
            .iter()
            .filter_map(|r| match method_code(&r.method) {
                Ok(code) => Some((*r, code)),
                Err(e) => {
                    // The public check id is fine to log; the ping key never is.
                    tracing::error!(check_id = %r.check_id, error = %e, "skipping a ping that cannot be stored");
                    None
                }
            })
            .collect();
        // `push_values` with no rows would build invalid SQL.
        if rows.is_empty() {
            continue;
        }
        // The address goes in as 4 or 16 raw bytes (column8). Text that is not an
        // IP (cannot come from `on_ping`) is kept as text (column9) rather than lost.
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO pings_new (check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms) \
             SELECT * FROM (SELECT (SELECT seq FROM checks WHERE id = v.column1) AS seq, \
             column2, column3, column4, column5, column6, column7, COALESCE(column8, column9), column10, column11, column12 FROM (",
        );
        qb.push_values(rows, |mut row, (r, method)| {
            let blob = r.remote_addr.as_deref().and_then(addr_to_blob);
            let text = if blob.is_none() {
                r.remote_addr.clone()
            } else {
                None
            };
            row.push_bind(r.check_id.to_string())
                .push_bind(r.n)
                .push_bind(kind_code(&r.kind))
                .push_bind(r.kind.exit_code().map(i64::from))
                .push_bind(r.rid.clone())
                .push_bind(ms(r.at))
                .push_bind(method)
                .push_bind(blob)
                .push_bind(text)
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

/// Persist a batch of events in one transaction, on a connection taken from
/// the pool. Only tests use it: the writer keeps its own connection and calls
/// `write_batch_on`.
#[cfg(test)]
pub(crate) async fn write_batch(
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
                    // A ping that takes a check down is a `fail` or a
                    // non-zero exit code: keep what the job said.
                    let detail = if f.to == crate::domain::model::Status::Down {
                        crate::notify::excerpt(&record.body)
                    } else {
                        None
                    };
                    insert_flip(&mut tx, f, detail.as_deref(), &mut stats).await?;
                }
                latest.insert(snapshot.check_id, snapshot);
            }
            WriteEvent::Flip { flip, snapshot } => {
                stats.pings += insert_pings(&mut tx, &pending).await? as usize;
                pending.clear();
                insert_flip(&mut tx, flip, None, &mut stats).await?;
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
/// only logged and counted; the next merge retries (nothing is trimmed
/// meanwhile). `keep` is passed on to [`merge_staged`], which trims each
/// staged check to its newest `keep` pings.
///
/// Staged pings that replaced a stored one with the same number are counted
/// and logged once per merge: they mean the history was edited or restored.
pub(crate) async fn merge_or_warn(conn: &mut sqlx::SqliteConnection, metrics: &Metrics, keep: u32) {
    note_merge(metrics, merge_staged(conn, keep).await);
}

/// Count and log the outcome of one merge (see [`merge_or_warn`]).
fn note_merge(metrics: &Metrics, res: Result<crate::db::pings::MergeStats, sqlx::Error>) {
    match res {
        Ok(stats) => {
            metrics.merge_failing.store(false, Ordering::Relaxed);
            if stats.conflicts > 0 {
                add(&metrics.ping_number_conflicts_total, stats.conflicts);
                tracing::warn!(
                    conflicts = stats.conflicts,
                    "staged pings replaced stored pings with the same number"
                );
            }
        }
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

/// Take a connection from the pool for the writer and give it its own page
/// cache size.
///
/// Only the writer touches pages all over the file: each merge deletes and
/// inserts the pings of thousands of checks in `pings_main`. With a full
/// database (100 000 checks, 583 MB), a bigger cache on this one connection
/// saved 30% more pings per second at 64 MiB and 50% more at 256 MiB than the
/// pool's 16 MiB (bench/RESULTS.md, 2026-12-05). The pool's other
/// connections only serve small reads, so they keep `sqlite_cache_mb`.
///
/// The pragma belongs to the connection, and the writer never hands its
/// connection back to the pool (it closes it when it replaces or ends it), so
/// the bigger cache never reaches a reader.
async fn acquire_writer_conn(
    pool: &SqlitePool,
    cache_mb: u32,
) -> Result<PoolConnection<Sqlite>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    // Negative cache_size means KiB rather than pages. A number, not user
    // text: `format!` cannot inject anything here.
    let set = format!("PRAGMA cache_size = -{}", u64::from(cache_mb) * 1024);
    if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(set))
        .execute(&mut *conn)
        .await
    {
        // Do not return a connection in an unknown state to the pool.
        conn.close_on_drop();
        return Err(e);
    }
    Ok(conn)
}

/// Check one connection out of the pool for the writer's whole life, retrying
/// with backoff if the pool cannot give one (the database just opened, so this
/// should succeed at once). Gives up, returning `None`, as soon as `drain` is
/// set: then [`WriterDb`] tries once more when it actually has to write.
async fn acquire_dedicated(
    pool: &SqlitePool,
    cache_mb: u32,
    drain: &mut watch::Receiver<bool>,
) -> Option<PoolConnection<Sqlite>> {
    let mut pause = RETRY_MIN;
    loop {
        tokio::select! {
            res = acquire_writer_conn(pool, cache_mb) => match res {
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
    /// Pings kept per check, passed to every merge.
    keep: u32,
    /// Page cache of every connection the writer takes, in MiB.
    cache_mb: u32,
}

impl WriterDb {
    /// Write `buf` as one batch. On success the buffer is emptied and `true`
    /// returned; on failure it is left untouched for the caller to retry,
    /// because dropping it could drop a flip and with it an alert.
    async fn flush(&mut self, buf: &mut Vec<WriteEvent>) -> bool {
        let n = buf.len() as u64;
        // Taken before the write: on success `buf` is cleared below.
        let buf_flip_times: Vec<chrono::DateTime<chrono::Utc>> = buf
            .iter()
            .filter_map(|ev| match ev {
                WriteEvent::Flip { flip, .. } => Some(flip.at),
                WriteEvent::Ping { flip, .. } => flip.as_ref().map(|f| f.at),
            })
            .collect();
        let res = match self.conn.as_mut() {
            Some(conn) => write_batch_on(conn, buf).await,
            // Bounded, so a shutdown budget still means something.
            None => match tokio::time::timeout(
                RETRY_MAX,
                acquire_writer_conn(&self.pool, self.cache_mb),
            )
            .await
            {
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
                // A flip is urgent, so how long it waited for this commit is
                // the number to watch. `max(0)`: a clock that moved backwards
                // must not wrap the unsigned value.
                let now = clock.now();
                let waited = buf_flip_times
                    .iter()
                    .map(|at| (now - *at).num_milliseconds().max(0) as u64)
                    .max();
                if let Some(ms) = waited {
                    metrics
                        .flip_commit_delay_max_ms
                        .fetch_max(ms, Ordering::Relaxed);
                }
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
        // Without a connection (a broken one was dropped), get one the way a
        // batch does, and keep it: `merge_staged` runs on one connection.
        if self.conn.is_none() {
            match tokio::time::timeout(RETRY_MAX, acquire_writer_conn(&self.pool, self.cache_mb))
                .await
            {
                Ok(Ok(conn)) => self.conn = Some(conn),
                Ok(Err(e)) => return note_merge(&self.metrics, Err(e)),
                Err(_) => return note_merge(&self.metrics, Err(sqlx::Error::PoolTimedOut)),
            }
        }
        if let Some(conn) = self.conn.as_mut() {
            merge_or_warn(conn, &self.metrics, self.keep).await;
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
    let conn = acquire_dedicated(&pool, cfg.cache_mb, &mut drain).await;
    let mut db = WriterDb {
        pool,
        conn,
        failures: 0,
        shutdown_failing_since: None,
        wake: outbox_wake,
        metrics: metrics.clone(),
        clock,
        keep: cfg.pings_kept,
        cache_mb: cfg.cache_mb,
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
mod tests;
