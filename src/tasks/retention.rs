//! Retention: keeps the database small by trimming old history.
//!
//! Each check keeps its newest N flips; delivered or permanently failed outbox
//! rows are dropped after 7 days. Pings are not trimmed here: the writer's
//! staged-ping merge keeps each check's newest `pings_kept_per_check` as it
//! moves them (`db::pings::merge_staged`).
//!
//! A pass only visits checks with a new flip since the previous pass (their
//! `flip_mark` moved), and trims them through their index, 200 checks per
//! statement with a pause between statements, so the writer is never blocked
//! behind a whole-table scan or a long transaction.
//! Pings alone open no transaction: on a busy server most checks only ping,
//! and each extra write transaction competes with the writer for the lock.
//! The first pass after a start visits every check once. The same task also
//! prunes the login-failure limiter, which is cheap housekeeping that needs a
//! periodic tick too.
//!
//! Rust concepts shown here:
//! - `tokio::time::interval` with `MissedTickBehavior::Delay`: a periodic loop
//!   that does not "catch up" with a burst of passes after a slow one.
//! - `chunks(n)`: processing a slice in fixed-size groups, one statement
//!   each, to keep every write-lock hold short.
//! - Running a statement on the pool instead of inside a transaction: each
//!   `await` gives the runtime away, and a transaction would keep the lock
//!   across it.
//! - `HashMap` as "what I saw last time", compared with the current state to
//!   find what changed (`changed_checks`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

use crate::common::clock::Clock;
use crate::db::{DbResult, ts};
use crate::domain::model::CheckId;
use crate::domain::state::Registry;

#[derive(Debug, Clone, Copy)]
pub struct RetentionConfig {
    pub flips_kept: u32,
    pub interval: Duration,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct RetentionStats {
    pub flips_deleted: u64,
    pub outbox_deleted: u64,
}

const OUTBOX_KEEP_DAYS: i64 = 7;
/// Checks trimmed per statement. One statement over 200 checks is a few
/// milliseconds of SQLite work.
const CHECKS_PER_STATEMENT: usize = 200;
/// Pause between two trim statements. A writer that finds the lock taken
/// waits inside SQLite's busy handler, which sleeps and retries, at most
/// 100 ms apart; it is not woken when the lock is freed. Write transactions
/// sent back to back free the lock only for microseconds between them, and
/// the writer sleeps through every such moment: before this pause, a first
/// pass over 100 000 checks held the lock 99.6% of the time for 7.7 s on a
/// loaded CPU, and the writer gave up after its 5 s `busy_timeout`
/// (bench/RESULTS.md, 2026-12-05). A pause longer than the busy handler's
/// longest sleep lets a waiting writer in after at most one statement.
const STATEMENT_PAUSE: Duration = Duration::from_millis(150);
// Checked when compiling: the pause must outlast the busy handler's 100 ms.
const _: () = assert!(STATEMENT_PAUSE.as_millis() > 100);

/// Delete the flips of a group of checks (?1: a JSON array of check ids) that
/// are older than each check's Nth newest (?2 = N - 1), never removing one
/// that still has a pending notification.
///
/// One statement for the whole group, not a transaction of one statement per
/// check: SQLite runs a statement start to finish on its worker thread, so
/// the write lock is held only while SQLite works. A transaction would also
/// hold it while this task waits to be polled between its statements, which
/// grows with the runtime's load (in the bench, 200 checks held it 5 ms on an
/// idle CPU and 17 to 46 ms on a loaded one).
///
/// `json_each` turns the array into rows; each check's cut-off and candidates
/// come from the `flips_check_id` index. `NOT EXISTS` looks each candidate up
/// through the `outbox_flip` index; `NOT IN (SELECT ...)` would first collect
/// every pending outbox row.
const TRIM_FLIPS_SQL: &str = "DELETE FROM flips WHERE id IN \
     (SELECT f.id FROM json_each(?1) AS c JOIN flips AS f ON f.check_id = c.value \
      WHERE f.id < (SELECT id FROM flips WHERE check_id = c.value ORDER BY id DESC LIMIT 1 OFFSET ?2)) \
     AND NOT EXISTS (SELECT 1 FROM outbox WHERE outbox.flip_id = flips.id AND state = 'pending')";

/// One retention pass over `changed` checks, plus old outbox rows.
///
/// The outbox cleanup runs even when the flip trim fails (say, the lock was
/// busy too long), so one bad pass does not let old outbox rows pile up. The
/// first error is still returned.
pub async fn run_once(
    pool: &SqlitePool,
    cfg: &RetentionConfig,
    now: DateTime<Utc>,
    changed: &[CheckId],
) -> DbResult<RetentionStats> {
    let flips = trim_flips(pool, cfg, changed).await;
    let outbox = delete_old_outbox(pool, now).await;
    Ok(RetentionStats {
        flips_deleted: flips?,
        outbox_deleted: outbox?,
    })
}

/// Keep each changed check's newest `flips_kept` flips; returns how many went.
async fn trim_flips(
    pool: &SqlitePool,
    cfg: &RetentionConfig,
    changed: &[CheckId],
) -> DbResult<u64> {
    let mut deleted = 0;
    // Config validation refuses 0; `max(1)` still guards a direct caller, as 0
    // would delete every flip, pending alerts included.
    let flip_offset = i64::from(cfg.flips_kept.max(1)) - 1;
    for (i, chunk) in changed.chunks(CHECKS_PER_STATEMENT).enumerate() {
        if i > 0 {
            tokio::time::sleep(STATEMENT_PAUSE).await;
        }
        deleted += sqlx::query(TRIM_FLIPS_SQL)
            .bind(json_ids(chunk))
            .bind(flip_offset)
            // The pool, not a transaction: the statement commits on its own.
            .execute(pool)
            .await?
            .rows_affected();
    }
    Ok(deleted)
}

/// Check ids as a JSON array of strings, the form `json_each` reads.
fn json_ids(ids: &[CheckId]) -> String {
    serde_json::Value::from(ids.iter().map(|id| id.to_string()).collect::<Vec<_>>()).to_string()
}

/// Drop delivered or permanently failed outbox rows older than 7 days.
async fn delete_old_outbox(pool: &SqlitePool, now: DateTime<Utc>) -> DbResult<u64> {
    let cutoff = ts(now - chrono::Duration::days(OUTBOX_KEEP_DAYS));
    Ok(sqlx::query!(
        "DELETE FROM outbox WHERE state IN ('sent', 'failed') AND updated_at < ?",
        cutoff
    )
    .execute(pool)
    .await?
    .rows_affected())
}

/// What a check looked like at the last pass: its `flip_mark`. It changes on
/// every flip, even one that ends on the status the last pass saw (Up -> Down
/// -> Up), which comparing the status alone would miss.
pub type Seen = u64;

/// Every check's current `flip_mark`, read by reference (no `Check` is cloned).
pub(crate) fn flip_marks(registry: &Registry) -> Vec<(CheckId, Seen)> {
    let mut current = Vec::with_capacity(registry.len());
    registry.for_each(|c| current.push((c.id, c.flip_mark)));
    current
}

/// Checks whose flip mark moved since the last pass. Updates `seen` and
/// forgets checks that no longer exist.
pub(crate) fn changed_checks(
    current: Vec<(CheckId, Seen)>,
    seen: &mut HashMap<CheckId, Seen>,
) -> Vec<CheckId> {
    let mut next = HashMap::with_capacity(current.len());
    let mut changed = Vec::new();
    for (id, now) in current {
        if seen.get(&id) != Some(&now) {
            changed.push(id);
        }
        next.insert(id, now);
    }
    *seen = next;
    changed
}

pub fn spawn_retention(
    pool: SqlitePool,
    cfg: RetentionConfig,
    clock: Arc<dyn Clock>,
    registry: Arc<Registry>,
    auth_failures: Arc<crate::http::rate_limit::FailureLimiter>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(cfg.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut seen = HashMap::new();
        loop {
            tick.tick().await;
            // Cheap; keeps the login/API-key failure map from growing forever.
            auth_failures.prune(std::time::Instant::now());
            let changed = changed_checks(flip_marks(&registry), &mut seen);
            let started = std::time::Instant::now();
            match run_once(&pool, &cfg, clock.now(), &changed).await {
                Ok(s) => tracing::debug!(
                    ?s,
                    checks = changed.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "retention pass"
                ),
                Err(e) => {
                    // Retry only this pass's checks next time: forgetting
                    // them makes them "changed" again. Clearing all of `seen`
                    // would make the next pass visit every check.
                    for id in &changed {
                        seen.remove(id);
                    }
                    if e.is_busy() {
                        // Expected under heavy load: the writer commits back
                        // to back (a flip flood after a restart, for one),
                        // and it has priority. Nothing is lost; the next pass
                        // tries these checks again.
                        tracing::warn!(
                            error = %e,
                            retry_in_secs = cfg.interval.as_secs(),
                            "retention pass postponed: the writer held the database"
                        );
                    } else {
                        tracing::error!(error = %e, "retention failed");
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, checks, ts};
    use crate::domain::model::{Check, Status};
    use crate::domain::schedule::period_secs;
    use chrono::{Duration as CDuration, TimeZone, Utc};
    use uuid::Uuid;

    fn t0() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
    }

    #[tokio::test]
    async fn retention_keeps_newest_flips_per_check() {
        let (pool, _d) = db::tests::test_pool().await;
        let mut ids = Vec::new();
        for _ in 0..2 {
            let id = check_with_pings(&pool, 0).await;
            add_flips(&pool, id, 5).await;
            ids.push(id);
        }
        let cfg = RetentionConfig {
            flips_kept: 3,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &ids).await.unwrap();
        assert_eq!(stats.flips_deleted, 4);
        for id in ids {
            assert_eq!(flips_of(&pool, id).await, 3);
        }
    }

    /// Pings are trimmed by the writer's merge now: a pass over changed checks
    /// deletes no ping, staged or merged, and still trims flips.
    #[tokio::test]
    async fn retention_leaves_pings_alone() {
        let (pool, _d) = db::tests::test_pool().await;
        let id = check_with_pings(&pool, 10).await;
        crate::db::pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
            .await
            .unwrap();
        sqlx::query("INSERT INTO pings (check_seq, n, kind, received_at, method, body) VALUES ((SELECT seq FROM checks WHERE id = ?), 11, 0, ?, 0, 'x')")
            .bind(id.to_string())
            .bind(t0().timestamp_millis())
            .execute(&pool)
            .await
            .unwrap();
        add_flips(&pool, id, 3).await;
        let cfg = RetentionConfig {
            flips_kept: 1,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &[id]).await.unwrap();
        assert_eq!(stats.flips_deleted, 2);
        assert_eq!(pings_of(&pool, id).await, 11);
        let staged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pings_new")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(staged, 1, "retention no longer merges");
    }

    #[tokio::test]
    async fn retention_drops_old_finished_outbox_rows() {
        let (pool, _d) = db::tests::test_pool().await;
        check_with_old_outbox(&pool).await;
        let cfg = RetentionConfig {
            flips_kept: 100,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &[]).await.unwrap();
        assert_eq!(stats.outbox_deleted, 2);
    }

    /// A flip whose alert has not been delivered yet must outlive trimming,
    /// otherwise the dispatcher would find an outbox row pointing at nothing.
    #[tokio::test]
    async fn retention_keeps_flips_with_pending_outbox() {
        let (pool, _d) = db::tests::test_pool().await;
        let c = Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "c",
            period_secs(60),
            CDuration::seconds(0),
            t0(),
        );
        checks::insert(&pool, &c).await.unwrap();
        let ch = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO channels (id, name, kind, config, created_at) VALUES (?, 'h', 'webhook', '{}', ?)")
            .bind(&ch).bind(ts(t0())).execute(&pool).await.unwrap();
        let mut flips = Vec::new();
        for _ in 0..3 {
            let id = sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
                .bind(c.id.to_string()).bind(ts(t0())).execute(&pool).await.unwrap().last_insert_rowid();
            flips.push(id);
        }
        // Only the oldest flip still has an undelivered alert.
        sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, ?, 'pending', ?, ?)")
            .bind(flips[0]).bind(&ch).bind(ts(t0())).bind(ts(t0())).execute(&pool).await.unwrap();
        let cfg = RetentionConfig {
            flips_kept: 1,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &[c.id]).await.unwrap();
        assert_eq!(stats.flips_deleted, 1);
        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM flips ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        // Oldest kept (pending alert), middle trimmed, newest kept (flips_kept = 1).
        assert_eq!(left, vec![flips[0], flips[2]]);
    }

    /// A check with one flip and four outbox rows: sent and failed 8 days old
    /// (to delete), sent 1 day old and pending 30 days old (to keep).
    async fn check_with_old_outbox(pool: &SqlitePool) -> Uuid {
        let c = Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "c",
            period_secs(60),
            CDuration::seconds(0),
            t0(),
        );
        checks::insert(pool, &c).await.unwrap();
        let ch = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO channels (id, name, kind, config, created_at) VALUES (?, 'h', 'webhook', '{}', ?)")
            .bind(&ch).bind(ts(t0())).execute(pool).await.unwrap();
        let flip = sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
            .bind(c.id.to_string()).bind(ts(t0())).execute(pool).await.unwrap().last_insert_rowid();
        for (state, age_days) in [("sent", 8), ("failed", 8), ("sent", 1), ("pending", 30)] {
            let at = ts(t0() - CDuration::days(age_days));
            sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, ?, ?, ?, ?)")
                .bind(flip).bind(&ch).bind(state).bind(&at).bind(&at).execute(pool).await.unwrap();
        }
        c.id
    }

    async fn check_with_pings(pool: &SqlitePool, n: i64) -> Uuid {
        let c = Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "c",
            period_secs(60),
            CDuration::seconds(0),
            t0(),
        );
        checks::insert(pool, &c).await.unwrap();
        for i in 0..n {
            sqlx::query("INSERT INTO pings (check_seq, n, kind, received_at, method, body) VALUES ((SELECT seq FROM checks WHERE id = ?), ?, 0, ?, 0, ?)")
                .bind(c.id.to_string())
                .bind(i + 1)
                .bind((t0() + CDuration::seconds(i)).timestamp_millis())
                .bind(i.to_string())
                .execute(pool)
                .await
                .unwrap();
        }
        c.id
    }

    async fn pings_of(pool: &SqlitePool, id: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM pings WHERE check_seq = (SELECT seq FROM checks WHERE id = ?)",
        )
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn add_flips(pool: &SqlitePool, id: Uuid, n: usize) {
        for _ in 0..n {
            sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
                .bind(id.to_string())
                .bind(ts(t0()))
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn flips_of(pool: &SqlitePool, id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM flips WHERE check_id = ?")
            .bind(id.to_string())
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Only the checks passed in are trimmed; the rest are not even looked at.
    #[tokio::test]
    async fn retention_only_touches_given_checks() {
        let (pool, _d) = db::tests::test_pool().await;
        let a = check_with_pings(&pool, 0).await;
        let b = check_with_pings(&pool, 0).await;
        add_flips(&pool, a, 5).await;
        add_flips(&pool, b, 5).await;
        let cfg = RetentionConfig {
            flips_kept: 2,
            interval: std::time::Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &[a]).await.unwrap();
        assert_eq!(stats.flips_deleted, 3);
        assert_eq!(flips_of(&pool, a).await, 2);
        assert_eq!(flips_of(&pool, b).await, 5);
    }

    /// The pending-outbox guard on the flip trim is a lookup through
    /// `outbox_flip` per candidate flip, not a list of every pending row, and
    /// each check's flips are found through `flips_check_id`.
    #[tokio::test]
    async fn flip_trim_uses_the_outbox_flip_index() {
        let (pool, _d) = db::tests::test_pool().await;
        let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {TRIM_FLIPS_SQL}"
        )))
        .bind("[]")
        .bind(99i64)
        .fetch_all(&pool)
        .await
        .unwrap();
        let plan: Vec<String> = rows.into_iter().map(|r| r.3).collect();
        let plan = plan.join(" | ");
        assert!(plan.contains("outbox_flip"), "{plan}");
        assert!(plan.contains("flips_check_id"), "{plan}");
        assert!(!plan.contains("SCAN outbox"), "{plan}");
        // The id list is the only thing scanned; flips are reached through
        // their index, never by reading the whole table.
        assert!(plan.contains("SCAN c VIRTUAL TABLE"), "{plan}");
        assert!(!plan.contains("SCAN flips"), "{plan}");
        assert!(!plan.contains("SCAN f "), "{plan}");
    }

    fn success() -> crate::domain::state::PingRequest {
        crate::domain::state::PingRequest {
            kind: crate::domain::model::PingKind::Success,
            rid: None,
            method: "GET".into(),
            remote_addr: None,
            user_agent: None,
            body: String::new(),
        }
    }

    /// Retention keys on flips: pings alone leave a check out of the pass (no
    /// flip-trim transaction for it); any flip brings it back, even a cycle
    /// that ends on the status the last pass saw.
    #[test]
    fn only_new_flips_make_a_check_changed() {
        let r = Registry::new();
        let c = Check::new_for_test(period_secs(60), CDuration::seconds(60), Status::Up);
        let id = c.id;
        r.insert(c);
        let mut seen = HashMap::new();
        assert_eq!(
            changed_checks(flip_marks(&r), &mut seen),
            vec![id],
            "the first pass after a start visits every check"
        );
        for _ in 0..3 {
            r.apply_ping_then(&id, success(), t0, |o| assert!(o.flip.is_none()))
                .unwrap();
        }
        assert_eq!(r.get(&id).unwrap().n_pings, 3);
        assert!(
            changed_checks(flip_marks(&r), &mut seen).is_empty(),
            "pings without a flip need no trim"
        );
        r.pause_then(&id, t0(), |_, _| ()).unwrap();
        assert_eq!(changed_checks(flip_marks(&r), &mut seen), vec![id]);
        // Paused -> Up -> Paused: same status as last pass, two new flips.
        r.apply_ping_then(&id, success(), t0, |o| assert!(o.flip.is_some()))
            .unwrap();
        r.pause_then(&id, t0(), |_, _| ()).unwrap();
        assert_eq!(changed_checks(flip_marks(&r), &mut seen), vec![id]);
        assert!(changed_checks(flip_marks(&r), &mut seen).is_empty());
    }

    /// A failing flip trim must not stop the outbox cleanup: both run, and
    /// the error is still returned so the caller retries those checks.
    #[tokio::test]
    async fn outbox_cleanup_runs_when_flip_trim_fails() {
        let (pool, _d) = db::tests::test_pool().await;
        let id = check_with_old_outbox(&pool).await;
        // Make every flip statement fail ("no such table: flips"); the outbox's
        // foreign key follows the rename, so its own DELETE still works.
        sqlx::query("ALTER TABLE flips RENAME TO flips_gone")
            .execute(&pool)
            .await
            .unwrap();
        let cfg = RetentionConfig {
            flips_kept: 1,
            interval: std::time::Duration::from_secs(300),
        };
        assert!(run_once(&pool, &cfg, t0(), &[id]).await.is_err());
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 2, "old sent and failed rows deleted anyway");
    }

    /// `n` checks, inserted in one transaction (fast), each with `flips` flips.
    async fn many_checks_with_flips(pool: &SqlitePool, n: usize, flips: usize) -> Vec<Uuid> {
        let mut tx = pool.begin().await.unwrap();
        let mut ids = Vec::with_capacity(n);
        for i in 0..n {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO checks (id, ping_key, name, schedule_kind, period_secs, grace_secs, status, created_at, updated_at) VALUES (?, ?, ?, 'period', 60, 0, 'up', ?, ?)")
                .bind(id.to_string())
                .bind(Uuid::new_v4().to_string())
                .bind(format!("c{i}"))
                .bind(ts(t0()))
                .bind(ts(t0()))
                .execute(&mut *tx)
                .await
                .unwrap();
            for _ in 0..flips {
                sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
                    .bind(id.to_string())
                    .bind(ts(t0()))
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            ids.push(id);
        }
        tx.commit().await.unwrap();
        ids
    }

    /// Another writer, on its own thread and connection, that takes the write
    /// lock again and again (as the writer's first INSERT does) until `stop`,
    /// giving up after `busy_timeout` like the real one. Returns how many
    /// times it got the lock, or the first "database is locked".
    fn lock_probe(
        path: std::path::PathBuf,
        busy_timeout: Duration,
        stop: Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<Result<u32, sqlx::Error>> {
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                use sqlx::Connection;
                let opts = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .busy_timeout(busy_timeout);
                let mut conn = sqlx::SqliteConnection::connect_with(&opts).await?;
                let mut got = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    sqlx::query("BEGIN IMMEDIATE").execute(&mut conn).await?;
                    sqlx::query("ROLLBACK").execute(&mut conn).await?;
                    got += 1;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(got)
            })
        })
    }

    /// The bug behind "database is locked" in the writer: a pass of many
    /// back-to-back write transactions held the lock 99.6% of the time
    /// (measured, bench/RESULTS.md). SQLite's busy handler is not woken when
    /// the lock is freed; it sleeps and retries, so a waiting writer almost
    /// never hit the microseconds between two transactions and timed out
    /// when the pass lasted longer than its `busy_timeout`.
    ///
    /// The fix is a pause between statements that outlasts the busy
    /// handler's longest sleep. The test checks that property, not a race:
    /// - the pass takes longer than the busy handler's longest sleep per gap
    ///   (a wall-clock lower bound, which no slow machine can break);
    /// - another writer gets the lock again and again *during* the pass.
    ///   Its `busy_timeout` is long (5 s) on purpose: one slow statement on a
    ///   busy CI runner may hold the lock for more than 100 ms, which is not
    ///   the bug. One long transaction would keep it out until the end.
    #[tokio::test]
    async fn a_long_pass_lets_a_waiting_writer_in() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (pool, dir) = db::tests::test_pool().await;
        let flips = 3;
        let statements = 12;
        let ids = many_checks_with_flips(&pool, statements * CHECKS_PER_STATEMENT, flips).await;
        let stop = Arc::new(AtomicBool::new(false));
        let probe = lock_probe(
            dir.path().join("t.db"),
            Duration::from_secs(5),
            stop.clone(),
        );
        let cfg = RetentionConfig {
            flips_kept: 1,
            interval: Duration::from_secs(300),
        };
        let started = std::time::Instant::now();
        let stats = run_once(&pool, &cfg, t0(), &ids).await.unwrap();
        let elapsed = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        let got = probe.join().unwrap().expect("the writer was locked out");

        // SQLite's busy handler sleeps up to 100 ms between retries; each gap
        // must outlast that. A literal, not STATEMENT_PAUSE: the test must
        // fail if that constant is lowered.
        let busy_handler_longest_sleep = Duration::from_millis(100);
        let gaps = statements as u32 - 1;
        assert!(
            elapsed > busy_handler_longest_sleep * gaps,
            "the pauses between statements are too short: the pass took {elapsed:?}"
        );
        // At least one entry per two gaps (a margin for a starved thread).
        assert!(
            got >= gaps / 2,
            "the writer got in {got} times during {gaps} pauses"
        );
        assert_eq!(stats.flips_deleted, ((flips - 1) * ids.len()) as u64);
    }

    /// The pass must also hold the lock only while SQLite works, not while
    /// its task waits to be polled again: on a busy runtime every await can
    /// take milliseconds, and a transaction of one statement per check held
    /// the lock across hundreds of them.
    ///
    /// Here a "hog" task blocks the runtime's only thread for 10 ms each time
    /// it runs, so each await of the pass costs at least that, and the other
    /// writer gives up after 500 ms.
    #[test]
    fn a_starved_pass_never_blocks_another_writer() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (pool, dir) = db::tests::test_pool().await;
            let ids = many_checks_with_flips(&pool, 2 * CHECKS_PER_STATEMENT, 3).await;
            let stop = Arc::new(AtomicBool::new(false));

            let hog_stop = stop.clone();
            let hog = tokio::spawn(async move {
                while !hog_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                    tokio::task::yield_now().await;
                }
            });
            let probe = lock_probe(
                dir.path().join("t.db"),
                Duration::from_millis(500),
                stop.clone(),
            );

            let cfg = RetentionConfig {
                flips_kept: 1,
                interval: Duration::from_secs(300),
            };
            let stats = run_once(&pool, &cfg, t0(), &ids).await.unwrap();
            stop.store(true, Ordering::Relaxed);
            hog.await.unwrap();
            let got = probe.join().unwrap().expect("the writer waited too long");
            assert!(got > 0);
            assert_eq!(stats.flips_deleted, 2 * ids.len() as u64);
        });
    }

    /// Several chunks in one pass: each check keeps exactly its newest
    /// `flips_kept`, flips with a pending alert survive, and checks not in
    /// the pass are not touched.
    #[tokio::test]
    async fn a_pass_over_many_chunks_keeps_newest_and_pending() {
        let (pool, _d) = db::tests::test_pool().await;
        let n = 2 * CHECKS_PER_STATEMENT + 7;
        let ids = many_checks_with_flips(&pool, n, 4).await;
        let other = many_checks_with_flips(&pool, 1, 4).await[0];
        // A pending alert on the oldest flip of every tenth check.
        let ch = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO channels (id, name, kind, config, created_at) VALUES (?, 'h', 'webhook', '{}', ?)")
            .bind(&ch).bind(ts(t0())).execute(&pool).await.unwrap();
        let mut pending = std::collections::HashSet::new();
        for id in ids.iter().step_by(10) {
            let oldest: i64 = sqlx::query_scalar("SELECT MIN(id) FROM flips WHERE check_id = ?")
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, ?, 'pending', ?, ?)")
                .bind(oldest).bind(&ch).bind(ts(t0())).bind(ts(t0())).execute(&pool).await.unwrap();
            pending.insert(oldest);
        }
        let newest: HashMap<Uuid, Vec<i64>> = {
            let mut m = HashMap::new();
            for id in &ids {
                let v: Vec<i64> = sqlx::query_scalar(
                    "SELECT id FROM flips WHERE check_id = ? ORDER BY id DESC LIMIT 2",
                )
                .bind(id.to_string())
                .fetch_all(&pool)
                .await
                .unwrap();
                m.insert(*id, v);
            }
            m
        };
        let cfg = RetentionConfig {
            flips_kept: 2,
            interval: Duration::from_secs(300),
        };
        let stats = run_once(&pool, &cfg, t0(), &ids).await.unwrap();
        assert_eq!(stats.flips_deleted, (2 * n - pending.len()) as u64);
        for id in &ids {
            let mut left: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM flips WHERE check_id = ? ORDER BY id DESC")
                    .bind(id.to_string())
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let mut want = newest[id].clone();
            if let Some(p) = left.iter().find(|f| pending.contains(f)) {
                want.push(*p);
            }
            left.sort_unstable();
            want.sort_unstable();
            assert_eq!(left, want, "check {id}");
        }
        assert_eq!(flips_of(&pool, other).await, 4);
    }

    #[test]
    fn changed_checks_since_last_pass() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut seen = std::collections::HashMap::new();
        let mut first = changed_checks(vec![(a, 5), (b, 0)], &mut seen);
        first.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(first, want, "first pass trims everything");
        // a flipped, b unchanged, c is new.
        let mut second = changed_checks(vec![(a, 9), (b, 0), (c, 1)], &mut seen);
        second.sort();
        let mut want = vec![a, c];
        want.sort();
        assert_eq!(second, want);
        assert_eq!(changed_checks(vec![(b, 12)], &mut seen), vec![b]);
        // Deleted checks are forgotten.
        assert_eq!(seen.len(), 1);
    }
}
