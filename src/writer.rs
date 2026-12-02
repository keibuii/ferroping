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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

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
        let now = ts(chrono::Utc::now());
        let n = sqlx::query!(
            r#"INSERT INTO outbox (flip_id, channel_id, next_attempt_at, updated_at)
               SELECT ?, channel_id, ?, ? FROM check_channels WHERE check_id = ?"#,
            flip_id,
            at,
            now,
            check_id
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        stats.outbox_rows += n as usize;
    }
    Ok(())
}

async fn insert_ping(tx: &mut sqlx::SqliteConnection, r: &PingRecord) -> Result<u64, sqlx::Error> {
    let check_id = r.check_id.to_string();
    let kind = r.kind.as_str();
    let exit_code = r.kind.exit_code().map(i64::from);
    let at = ts(r.at);
    Ok(sqlx::query!(
        r#"INSERT INTO pings (check_id, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
           SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ? WHERE EXISTS (SELECT 1 FROM checks WHERE id = ?)"#,
        check_id,
        kind,
        exit_code,
        r.rid,
        at,
        r.method,
        r.remote_addr,
        r.user_agent,
        r.body,
        r.duration_ms,
        check_id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected())
}

async fn update_runtime(
    tx: &mut sqlx::SqliteConnection,
    s: &RuntimeSnapshot,
) -> Result<(), sqlx::Error> {
    let id = s.check_id.to_string();
    let status = s.status.as_str();
    let last_ping = s.last_ping_at.map(ts);
    let last_start = s.last_start_at.map(ts);
    sqlx::query!(
        r#"UPDATE checks SET status = ?, last_ping_at = ?, last_start_at = ?, last_start_rid = ?,
             last_duration_ms = ?, n_pings = ?
           WHERE id = ?"#,
        status,
        last_ping,
        last_start,
        s.last_start_rid,
        s.last_duration_ms,
        s.n_pings,
        id
    )
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Persist a batch of events in one transaction.
pub async fn write_batch(
    pool: &SqlitePool,
    events: Vec<WriteEvent>,
) -> Result<BatchStats, sqlx::Error> {
    let started = Instant::now();
    let mut stats = BatchStats {
        events: events.len(),
        ..Default::default()
    };
    // Only the latest snapshot per check matters.
    let mut latest: HashMap<CheckId, RuntimeSnapshot> = HashMap::new();
    let mut tx = pool.begin().await?;
    for ev in events {
        match ev {
            WriteEvent::Ping {
                record,
                snapshot,
                flip,
            } => {
                stats.pings += insert_ping(&mut tx, &record).await? as usize;
                if let Some(f) = &flip {
                    insert_flip(&mut tx, f, &mut stats).await?;
                }
                latest.insert(snapshot.check_id, snapshot);
            }
            WriteEvent::Flip { flip, snapshot } => {
                insert_flip(&mut tx, &flip, &mut stats).await?;
                latest.insert(snapshot.check_id, snapshot);
            }
        }
    }
    for snap in latest.values() {
        update_runtime(&mut tx, snap).await?;
    }
    tx.commit().await?;
    stats.elapsed = started.elapsed();
    Ok(stats)
}

/// Spawn the writer loop. It ends after the channel is closed and drained.
pub fn spawn_writer(
    pool: SqlitePool,
    mut rx: mpsc::Receiver<WriteEvent>,
    cfg: WriterConfig,
    outbox_wake: Arc<Notify>,
    metrics: Arc<Metrics>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf: Vec<WriteEvent> = Vec::with_capacity(cfg.batch_max.min(10_000));
        let mut closed = false;
        while !closed {
            // Wait (without a timer) for the first event of the next batch.
            match rx.recv().await {
                Some(ev) => buf.push(ev),
                None => break,
            }
            let mut urgent = buf[0].has_flip();
            let flush_at = tokio::time::Instant::now() + cfg.flush_interval;
            while buf.len() < cfg.batch_max {
                // Take whatever is already queued without waiting.
                match rx.try_recv() {
                    Ok(ev) => {
                        urgent |= ev.has_flip();
                        buf.push(ev);
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) if urgent => break,
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
                tokio::select! {
                    ev = rx.recv() => match ev {
                        Some(ev) => {
                            urgent |= ev.has_flip();
                            buf.push(ev);
                        }
                        None => {
                            closed = true;
                            break;
                        }
                    },
                    _ = tokio::time::sleep_until(flush_at) => break,
                }
            }
            flush(&pool, &mut buf, &outbox_wake, &metrics).await;
        }
        if !buf.is_empty() {
            flush(&pool, &mut buf, &outbox_wake, &metrics).await;
        }
        tracing::debug!("writer stopped");
    })
}

async fn flush(pool: &SqlitePool, buf: &mut Vec<WriteEvent>, wake: &Notify, metrics: &Metrics) {
    let events = std::mem::take(buf);
    let n = events.len() as u64;
    match write_batch(pool, events).await {
        Ok(stats) => {
            add(&metrics.writer_batches_total, 1);
            add(&metrics.writer_events_total, n);
            add(
                &metrics.writer_batch_micros_sum,
                stats.elapsed.as_micros() as u64,
            );
            if stats.outbox_rows > 0 {
                wake.notify_one();
            }
        }
        Err(e) => {
            // Never panic: log, count, and drop this batch. State in memory is
            // still correct and will be written by the next snapshot.
            add(&metrics.writer_errors_total, 1);
            tracing::error!(error = %e, events = n, "writer batch failed");
        }
    }
}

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
        let stats = write_batch(&pool, events).await.unwrap();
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
        let stats = write_batch(&pool, vec![flip_event(&c, Status::Up, Status::Down)])
            .await
            .unwrap();
        assert_eq!((stats.flips, stats.outbox_rows), (1, 2));
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 1);
        let due = db::outbox::due(&pool, t0(), 10).await.unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(
            checks::get(&pool, c.id).await.unwrap().unwrap().status,
            Status::Down
        );
    }

    #[tokio::test]
    async fn non_notifying_flip_writes_no_outbox() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = make_check(&pool, 1).await;
        write_batch(&pool, vec![flip_event(&c, Status::New, Status::Up)])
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
        write_batch(&pool, events).await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM flips").await, 0);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM outbox").await, 0);
        assert!(checks::get(&pool, a.id).await.unwrap().is_none());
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
