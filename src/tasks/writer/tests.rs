//! Tests for the writer: batching, flips with their outbox rows, retries with
//! backoff, the staged-ping merge, shutdown draining and the writer thread.
//!
//! They live in their own file so `mod.rs` stays the writer itself; as a child
//! module they still see its private items through `use super::*`.

use super::*;
use crate::db::{self, channels, checks};
use crate::domain::model::{Check, Flip, PingKind, Status};
use crate::domain::schedule::period_secs;
use crate::domain::state::{PingRecord, RuntimeSnapshot};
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
            n,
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
        Arc::new(crate::common::clock::SystemClock),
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
async fn writer_db(pool: &SqlitePool, metrics: Arc<Metrics>, clock: Arc<dyn Clock>) -> WriterDb {
    WriterDb {
        pool: pool.clone(),
        conn: Some(acquire_writer_conn(pool, 1).await.unwrap()),
        failures: 0,
        shutdown_failing_since: None,
        wake: Arc::new(Notify::new()),
        metrics,
        clock,
        keep: 100,
        cache_mb: 1,
    }
}

/// A failing batch marks the writer unhealthy (so /readyz can say so);
/// the next successful batch clears it.
#[tokio::test]
async fn flush_failure_keeps_batch_and_success_clears_writer_failing() {
    let (pool, _d) = db::tests::test_pool().await;
    let c = make_check(&pool, 0).await;
    let metrics = Arc::new(Metrics::default());
    let clock = Arc::new(crate::common::clock::JumpClock::new(Utc::now()));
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
        Arc::new(crate::common::clock::SystemClock),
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
    let mut wdb = writer_db(
        &pool,
        metrics.clone(),
        Arc::new(crate::common::clock::SystemClock),
    )
    .await;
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
        Arc::new(crate::common::clock::SystemClock),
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
    sqlx::query(
        "CREATE TRIGGER no_merge BEFORE INSERT ON pings_main BEGIN SELECT RAISE(ABORT, 'x'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let metrics = Metrics::default();
    merge_or_warn(&mut pool.acquire().await.unwrap(), &metrics, 100).await;
    assert_eq!(metrics.merge_errors_total.load(Ordering::Relaxed), 1);
    assert!(metrics.merge_failing.load(Ordering::Relaxed));
    sqlx::query("DROP TRIGGER no_merge")
        .execute(&pool)
        .await
        .unwrap();
    merge_or_warn(&mut pool.acquire().await.unwrap(), &metrics, 100).await;
    assert_eq!(metrics.merge_errors_total.load(Ordering::Relaxed), 1);
    assert!(!metrics.merge_failing.load(Ordering::Relaxed));
}

/// A ping with a method the schema has no code for is skipped and logged; the
/// rest of the batch is still written (a failed batch would be retried forever).
#[tokio::test]
async fn unknown_method_skips_only_that_ping() {
    let (pool, _d) = db::tests::test_pool().await;
    let a = make_check(&pool, 0).await;
    let mut bad = ping_event(&a, 2);
    if let WriteEvent::Ping { record, .. } = &mut bad {
        record.method = "PUT".into();
    }
    let stats = write_batch(&pool, &[ping_event(&a, 1), bad, ping_event(&a, 3)])
        .await
        .unwrap();
    assert_eq!(stats.pings, 2);
    let ns: Vec<i64> = sqlx::query_scalar("SELECT n FROM pings ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ns, vec![1, 3]);
    // A batch made only of such pings writes nothing and does not fail.
    let mut only_bad = ping_event(&a, 4);
    if let WriteEvent::Ping { record, .. } = &mut only_bad {
        record.method = "PUT".into();
    }
    assert_eq!(write_batch(&pool, &[only_bad]).await.unwrap().pings, 0);
}

/// A staged ping whose number is already stored is counted, not a failure.
#[tokio::test]
async fn merge_or_warn_counts_number_conflicts() {
    let (pool, _d) = db::tests::test_pool().await;
    let a = make_check(&pool, 0).await;
    let metrics = Metrics::default();
    write_batch(&pool, &[ping_event(&a, 1)]).await.unwrap();
    merge_or_warn(&mut pool.acquire().await.unwrap(), &metrics, 100).await;
    // The same number again, as after restoring an older database.
    write_batch(&pool, &[ping_event(&a, 1), ping_event(&a, 2)])
        .await
        .unwrap();
    merge_or_warn(&mut pool.acquire().await.unwrap(), &metrics, 100).await;
    assert_eq!(
        metrics.ping_number_conflicts_total.load(Ordering::Relaxed),
        1
    );
    assert!(!metrics.merge_failing.load(Ordering::Relaxed));
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 2);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 0);
}

#[tokio::test]
async fn pings_are_staged_then_merged_in_order() {
    let (pool, _d) = db::tests::test_pool().await;
    let a = make_check(&pool, 0).await;
    let evs: Vec<_> = (1..=3).map(|n| ping_event(&a, n)).collect();
    write_batch(&pool, &evs).await.unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 3);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_main").await, 0);
    assert_eq!(
        merge_staged(&mut pool.acquire().await.unwrap(), 100)
            .await
            .unwrap()
            .moved,
        3
    );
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
        Arc::new(crate::common::clock::SystemClock),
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
    let (flip_at, updated): (String, String) =
        sqlx::query_as("SELECT f.at, o.updated_at FROM outbox o JOIN flips f ON f.id = o.flip_id")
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
            pings_kept: 100,
            cache_mb: 1,
        },
        Arc::new(Notify::new()),
        Arc::new(Metrics::default()),
        Arc::new(crate::common::clock::SystemClock),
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

/// The merge on shutdown trims to the writer's `pings_kept`.
#[tokio::test]
async fn shutdown_merge_trims() {
    let (pool, _d) = db::tests::test_pool().await;
    let c = make_check(&pool, 0).await;
    let (tx, rx) = mpsc::channel(100);
    let (drain, drain_rx) = watch::channel(false);
    let handle = spawn_writer(
        pool.clone(),
        rx,
        WriterConfig {
            pings_kept: 2,
            ..cfg(Duration::from_secs(60))
        },
        Arc::new(Notify::new()),
        Arc::new(Metrics::default()),
        Arc::new(crate::common::clock::SystemClock),
        drain_rx,
    );
    for n in 1..=5 {
        tx.send(ping_event(&c, n)).await.unwrap();
    }
    drain.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("writer stops on drain")
        .unwrap();
    let ns: Vec<i64> = sqlx::query_scalar("SELECT n FROM pings_main ORDER BY n")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ns, vec![4, 5]);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM pings_new").await, 0);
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
        Arc::new(crate::common::clock::SystemClock),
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
        Arc::new(crate::common::clock::SystemClock),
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
        pings_kept: 100,
        cache_mb: 1,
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
        Arc::new(crate::common::clock::SystemClock),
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
        Arc::new(crate::common::clock::SystemClock),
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

/// The metric holds the longest delay between a flip's own time and the commit
/// that stored it; a quicker flip later must not lower it.
#[tokio::test]
async fn flip_commit_delay_is_recorded() {
    let (pool, _d) = db::tests::test_pool().await;
    let c = make_check(&pool, 0).await;
    let metrics = Arc::new(Metrics::default());
    let clock = Arc::new(crate::common::clock::JumpClock::new(
        t0() + CDuration::milliseconds(1500),
    ));
    let mut wdb = writer_db(&pool, metrics.clone(), clock.clone()).await;
    let delay = || metrics.flip_commit_delay_max_ms.load(Ordering::Relaxed);
    assert_eq!(delay(), 0);

    // The flip happened at t0, the clock now reads t0 + 1.5 s.
    let mut buf = vec![flip_event(&c, Status::Up, Status::Down)];
    assert!(wdb.flush(&mut buf).await);
    assert!(delay() >= 1500, "got {} ms", delay());
    let recorded = delay();

    // A flip only 0.2 s old does not lower the maximum.
    let mut ev = flip_event(&c, Status::Down, Status::Up);
    if let WriteEvent::Flip { flip, .. } = &mut ev {
        flip.at = clock.now() - CDuration::milliseconds(200);
    }
    let mut buf = vec![ev];
    assert!(wdb.flush(&mut buf).await);
    assert_eq!(delay(), recorded);

    // A batch of pings only leaves it alone.
    let mut buf = vec![ping_event(&c, 1)];
    assert!(wdb.flush(&mut buf).await);
    assert_eq!(delay(), recorded);
}

/// The writer's connection gets `writer_cache_mb`; the pool's other
/// connections keep `sqlite_cache_mb`, even while the writer holds its own.
#[tokio::test]
async fn writer_connection_has_its_own_cache_size() {
    async fn cache_kib(conn: &mut sqlx::SqliteConnection) -> i64 {
        sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(conn)
            .await
            .unwrap()
    }
    let (pool, _d) = db::tests::test_pool().await;
    let mut writer = acquire_writer_conn(&pool, 64).await.unwrap();
    assert_eq!(cache_kib(&mut writer).await, -64 * 1024);
    let mut reader = pool.acquire().await.unwrap();
    assert_eq!(
        cache_kib(&mut reader).await,
        -i64::from(db::DEFAULT_CACHE_MB) * 1024
    );
}
