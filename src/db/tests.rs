//! Tests for the repository functions against a real temporary SQLite file.

use chrono::{Duration, TimeZone, Utc};
use uuid::Uuid;

use super::*;
use crate::domain::model::{Check, Flip, Status};
use crate::domain::schedule::{compile_cron, period_secs};

pub(crate) async fn test_pool() -> (SqlitePool, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let pool = connect(&dir.path().join("t.db")).await.unwrap();
    (pool, dir)
}

fn t0() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

fn webhook(name: &str) -> channels::ChannelRow {
    channels::ChannelRow {
        id: Uuid::new_v4(),
        name: name.into(),
        kind: channels::ChannelKind::Webhook,
        config: serde_json::json!({"url": "http://example.invalid/hook"}),
        created_at: t0(),
    }
}

async fn insert_flip(pool: &SqlitePool, check_id: Uuid) -> i64 {
    let id = check_id.to_string();
    let at = ts(t0());
    sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'deadline missed')")
        .bind(&id)
        .bind(&at)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
}

async fn insert_outbox(
    pool: &SqlitePool,
    flip_id: i64,
    channel: Uuid,
    state: &str,
    next: chrono::DateTime<Utc>,
) -> i64 {
    sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, ?, ?, ?, ?)")
        .bind(flip_id)
        .bind(channel.to_string())
        .bind(state)
        .bind(ts(next))
        .bind(ts(t0()))
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
}

#[test]
fn timestamps_are_fixed_width_and_roundtrip() {
    let a = t0();
    let b = t0() + Duration::milliseconds(5);
    assert_eq!(ts(a), "2026-12-02T12:00:00.000Z");
    assert!(ts(a) < ts(b));
    assert_eq!(parse_ts(&ts(b)).unwrap(), b);
}

#[tokio::test]
async fn checks_roundtrip_period_and_cron() {
    let (pool, _d) = test_pool().await;
    let ch = webhook("hook");
    channels::insert(&pool, &ch).await.unwrap();

    let mut a = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "backup",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    a.description = "nightly backup".into();
    a.tags = vec!["db".into(), "prod".into()];
    a.channel_ids = vec![ch.id];
    let schedule = compile_cron("0 9 * * *", "Asia/Ho_Chi_Minh").unwrap();
    let b = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "report",
        schedule,
        Duration::seconds(0),
        t0(),
    );
    checks::insert(&pool, &a).await.unwrap();
    checks::insert(&pool, &b).await.unwrap();

    let loaded = checks::load_all(&pool).await.unwrap();
    assert!(loaded.unreadable.is_empty());
    let mut all = loaded.checks;
    all.sort_by(|x, y| x.name.cmp(&y.name));
    assert_eq!(all, vec![a.clone(), b]);
    assert_eq!(checks::get(&pool, a.id).await.unwrap(), Some(a));
}

#[tokio::test]
async fn update_config_does_not_touch_runtime_columns() {
    let (pool, _d) = test_pool().await;
    let mut c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "x",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    sqlx::query("UPDATE checks SET status = 'down', n_pings = 5 WHERE id = ?")
        .bind(c.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    c.name = "renamed".into();
    c.schedule = period_secs(600);
    checks::update_config(&pool, &c).await.unwrap();
    let got = checks::get(&pool, c.id).await.unwrap().unwrap();
    assert_eq!(got.name, "renamed");
    assert_eq!(got.schedule, period_secs(600));
    assert_eq!(got.status, Status::Down);
    assert_eq!(got.n_pings, 5);
}

#[tokio::test]
async fn delete_cascades_pings_flips_links() {
    let (pool, _d) = test_pool().await;
    let ch = webhook("hook");
    channels::insert(&pool, &ch).await.unwrap();
    let mut c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "x",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    c.channel_ids = vec![ch.id];
    checks::insert(&pool, &c).await.unwrap();
    insert_flip(&pool, c.id).await;
    sqlx::query(
        "INSERT INTO pings (check_seq, n, kind, received_at, method) VALUES ((SELECT seq FROM checks WHERE id = ?), 1, 0, ?, 0)",
    )
    .bind(c.id.to_string())
    .bind(pings::ms(t0()))
    .execute(&pool)
    .await
    .unwrap();

    assert!(checks::delete(&pool, c.id).await.unwrap());
    assert!(!checks::delete(&pool, c.id).await.unwrap());
    for table in ["pings", "flips", "check_channels"] {
        let n: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[tokio::test]
async fn channels_crud() {
    let (pool, _d) = test_pool().await;
    let mut ch = webhook("a");
    channels::insert(&pool, &ch).await.unwrap();
    assert_eq!(channels::list(&pool).await.unwrap(), vec![ch.clone()]);
    ch.name = "b".into();
    ch.config = serde_json::json!({"url": "http://other.invalid"});
    assert!(channels::update(&pool, &ch).await.unwrap());
    assert_eq!(channels::get(&pool, ch.id).await.unwrap(), Some(ch.clone()));
    assert!(channels::delete(&pool, ch.id).await.unwrap());
    assert_eq!(channels::get(&pool, ch.id).await.unwrap(), None);
}

#[tokio::test]
async fn ping_key_is_stored_and_unique() {
    let (pool, _d) = test_pool().await;
    let a = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "a",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &a).await.unwrap();
    assert_eq!(
        checks::get(&pool, a.id).await.unwrap().unwrap().ping_key,
        a.ping_key
    );
    // Another check (new id) with the same key is refused by the schema.
    let mut b = a.clone();
    b.id = Uuid::new_v4();
    let err = checks::insert(&pool, &b).await.unwrap_err();
    assert!(err.is_unique_violation(), "{err}");
}

/// "database is locked" (another connection holds the write lock longer than
/// `busy_timeout`) is told apart from other errors, so a background task can
/// treat it as "try later" instead of a failure.
#[tokio::test]
async fn a_held_write_lock_is_a_busy_error() {
    use sqlx::Connection;
    let (pool, dir) = test_pool().await;
    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let opts = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.path().join("t.db"))
        .busy_timeout(std::time::Duration::ZERO);
    let mut other = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
    let err = DbError::from(
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .unwrap_err(),
    );
    assert!(err.is_busy(), "{err}");
    assert!(!err.is_unique_violation());
    assert!(!DbError::Corrupt("x".into()).is_busy());
    sqlx::query("ROLLBACK").execute(&mut *holder).await.unwrap();
}

#[tokio::test]
async fn pings_and_flips_list_newest_first() {
    let (pool, _d) = test_pool().await;
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "x",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    // Kind codes: 1 start, 0 success; method 2 is POST.
    for (i, kind) in [1i64, 0].iter().enumerate() {
        sqlx::query("INSERT INTO pings (check_seq, n, kind, received_at, method, body) VALUES ((SELECT seq FROM checks WHERE id = ?), ?, ?, ?, 2, 'hi')")
            .bind(c.id.to_string())
            .bind(i as i64 + 1)
            .bind(kind)
            .bind(pings::ms(t0() + Duration::seconds(i as i64)))
            .execute(&pool)
            .await
            .unwrap();
    }
    let p = pings::list_for_check(&pool, c.id, 10).await.unwrap();
    assert_eq!(p.len(), 2);
    assert_eq!(p[0].kind, crate::domain::model::PingKind::Success);
    assert_eq!(p[0].body, "hi");
    assert_eq!(
        pings::list_for_check(&pool, c.id, 1).await.unwrap().len(),
        1
    );

    insert_flip(&pool, c.id).await;
    let f = pings::list_flips(&pool, c.id, 10).await.unwrap();
    assert_eq!(
        f,
        vec![Flip {
            check_id: c.id,
            from: Status::Up,
            to: Status::Down,
            at: t0(),
            reason: "deadline missed".into()
        }]
    );
}

#[tokio::test]
async fn outbox_due_respects_state_and_time() {
    let (pool, _d) = test_pool().await;
    let ch = webhook("hook");
    channels::insert(&pool, &ch).await.unwrap();
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "backup",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    let flip = insert_flip(&pool, c.id).await;
    let due = insert_outbox(&pool, flip, ch.id, "pending", t0() - Duration::seconds(1)).await;
    insert_outbox(&pool, flip, ch.id, "pending", t0() + Duration::seconds(30)).await;
    insert_outbox(&pool, flip, ch.id, "sent", t0() - Duration::seconds(1)).await;

    let items: Vec<_> = outbox::due(&pool, t0(), 10, 100, |_| false)
        .await
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, due);
    assert_eq!(items[0].check_name, "backup");
    assert_eq!(items[0].flip.to, Status::Down);
    assert_eq!(items[0].channel, ch);
    assert_eq!(outbox::pending_count(&pool).await.unwrap(), 2);
    // The next row to become due after t0 is the one at t0 + 30 s; the
    // one already due does not count.
    assert_eq!(
        outbox::next_due_after(&pool, t0()).await.unwrap(),
        Some(t0() + Duration::seconds(30))
    );
}

#[tokio::test]
async fn mark_retry_then_failed() {
    let (pool, _d) = test_pool().await;
    let ch = webhook("hook");
    channels::insert(&pool, &ch).await.unwrap();
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "x",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    let flip = insert_flip(&pool, c.id).await;
    let id = insert_outbox(&pool, flip, ch.id, "pending", t0()).await;

    outbox::mark_retry(&pool, id, 1, t0() + Duration::seconds(10), "boom", t0())
        .await
        .unwrap();
    assert!(
        outbox::due(&pool, t0(), 10, 10, |_| false)
            .await
            .unwrap()
            .is_empty()
    );
    let again = outbox::due(&pool, t0() + Duration::seconds(10), 10, 10, |_| false)
        .await
        .unwrap();
    assert_eq!(again[0].as_ref().unwrap().attempts, 1);

    outbox::mark_failed(&pool, id, 5, "still boom", t0())
        .await
        .unwrap();
    assert!(
        outbox::due(&pool, t0() + Duration::days(1), 10, 10, |_| false)
            .await
            .unwrap()
            .is_empty()
    );
    let (state, err): (String, Option<String>) =
        sqlx::query_as("SELECT state, last_error FROM outbox WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "failed");
    assert_eq!(err.as_deref(), Some("still boom"));

    let id2 = insert_outbox(&pool, flip, ch.id, "pending", t0()).await;
    outbox::mark_sent(&pool, id2, t0()).await.unwrap();
    assert_eq!(outbox::pending_count(&pool).await.unwrap(), 0);
}

/// Pings are keyed by the check's small integer `seq`, not its 36-byte UUID:
/// the per-check index is the hottest structure under load, and a TEXT key
/// made it several times larger (writer throughput 6k → 20k events/s).
#[tokio::test]
async fn pings_index_uses_integer_check_key() {
    let (pool, _d) = test_pool().await;
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_index_info('pings_main_check_n')")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(cols, vec!["check_seq", "n"]);
    let ty: String =
        sqlx::query_scalar("SELECT type FROM pragma_table_info('pings') WHERE name = 'check_seq'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ty, "INTEGER");
}

#[tokio::test]
async fn connect_applies_page_cache_size() {
    let dir = tempfile::tempdir().unwrap();
    let pool = super::connect_tuned(&dir.path().join("c.db"), 32)
        .await
        .unwrap();
    let kib: i64 = sqlx::query_scalar("PRAGMA cache_size")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kib, -32 * 1024, "negative = KiB");
    assert_eq!(crate::common::config::Config::default().sqlite_cache_mb, 16);
}

/// Temp tables/indexes live in memory: the container image has no /tmp, and
/// SQLite failed every bulk write with SQLITE_IOERR_GETTEMPPATH without this.
#[tokio::test]
async fn connect_keeps_temp_storage_in_memory() {
    let (pool, _d) = test_pool().await;
    let mode: i64 = sqlx::query_scalar("PRAGMA temp_store")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mode, 2, "2 = MEMORY");
}

/// A deleted check's `seq` is never handed to a new check, so nothing keyed by
/// `seq` (now or in a future side store) can be mistaken for the new check's.
#[tokio::test]
async fn check_seq_is_never_reused() {
    let (pool, _d) = test_pool().await;
    let mk = || {
        Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "x",
            period_secs(300),
            Duration::seconds(60),
            t0(),
        )
    };
    let a = mk();
    let b = mk();
    checks::insert(&pool, &a).await.unwrap();
    checks::insert(&pool, &b).await.unwrap();
    let seq_of = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT seq FROM checks WHERE id = ?")
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let b_seq = seq_of(b.id).await;
    checks::delete(&pool, b.id).await.unwrap();
    let c = mk();
    checks::insert(&pool, &c).await.unwrap();
    assert!(seq_of(c.id).await > b_seq);
}

/// 16 KiB pages hold four times as many index entries as the default 4 KiB,
/// so a batch of random-check pings dirties far fewer pages.
#[tokio::test]
async fn new_database_uses_16k_pages() {
    let (pool, _d) = test_pool().await;
    let size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(size, 16384);
}

/// Reading a check's recent pings through the `pings` view must use the
/// per-check index on the big table, never scan it, and must not sort the
/// check's rows: ordering by `n` lets SQLite merge the two index streams.
#[tokio::test]
async fn recent_pings_read_uses_the_index() {
    let (pool, _d) = test_pool().await;
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        // `n` must be among the selected columns, as it is in
        // `list_for_check`: only then can SQLite push the ORDER BY into each
        // side of the UNION ALL and merge the two index streams.
        "EXPLAIN QUERY PLAN SELECT n, kind, body FROM pings \
         WHERE check_seq = (SELECT seq FROM checks WHERE id = ?) ORDER BY n DESC LIMIT ?",
    )
    .bind("x")
    .bind(50i64)
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan: Vec<String> = rows.into_iter().map(|r| r.3).collect();
    let plan = plan.join(" | ");
    assert!(plan.contains("pings_main_check_n"), "{plan}");
    assert!(plan.contains("pings_new_check_n"), "{plan}");
    assert!(!plan.contains("SCAN pings_main"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
}

/// Deleting a flip (retention, or a check delete cascading) makes SQLite look
/// up `outbox` rows by `flip_id` for the foreign key. Without an index that is
/// a scan of the whole outbox per deleted flip, under the write lock.
#[tokio::test]
async fn outbox_lookup_by_flip_uses_an_index() {
    let (pool, _d) = test_pool().await;
    let rows: Vec<(i64, i64, i64, String)> =
        sqlx::query_as("EXPLAIN QUERY PLAN SELECT 1 FROM outbox WHERE flip_id = ?")
            .bind(1i64)
            .fetch_all(&pool)
            .await
            .unwrap();
    let plan: Vec<String> = rows.into_iter().map(|r| r.3).collect();
    let plan = plan.join(" | ");
    assert!(!plan.contains("SCAN outbox"), "{plan}");
}

/// Joins column 4 (`detail`) of `EXPLAIN QUERY PLAN` into one string.
async fn plan_of(pool: &sqlx::SqlitePool, sql: String) -> String {
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind("x")
        .fetch_all(pool)
        .await
        .unwrap();
    rows.into_iter()
        .map(|r| r.3)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Deleting a channel cascades to `check_channels` and `outbox`, and SQLite
/// finds those child rows by `channel_id`. Both tables need an index on it,
/// otherwise every channel delete scans them under the write lock.
#[tokio::test]
async fn deleting_a_channel_uses_indexes() {
    let (pool, _d) = test_pool().await;
    for table in ["check_channels", "outbox"] {
        let plan = plan_of(
            &pool,
            format!("EXPLAIN QUERY PLAN SELECT 1 FROM {table} WHERE channel_id = ?"),
        )
        .await;
        assert!(
            plan.contains("USING COVERING INDEX") || plan.contains("USING INDEX"),
            "{table}: {plan}"
        );
        assert!(!plan.contains("SCAN"), "{table}: {plan}");
    }
}

/// The retention pass deletes finished outbox rows by `(state, updated_at)`.
/// The SQL here is copied from `tasks/retention.rs`, so the test covers the real query.
#[tokio::test]
async fn outbox_cleanup_uses_index() {
    let (pool, _d) = test_pool().await;
    let plan = plan_of(
        &pool,
        "EXPLAIN QUERY PLAN DELETE FROM outbox WHERE state IN ('sent', 'failed') AND updated_at < ?"
            .to_string(),
    )
    .await;
    assert!(plan.contains("outbox_done"), "{plan}");
}

/// The dispatcher picks due rows one channel at a time, and every step must
/// cost what it returns, not the size of the backlog: an outage can leave
/// 100k+ pending rows, and the dispatcher looks again after every pass.
///
/// - `due_in_channel` reads the channel's due rows straight off
///   `outbox_channel_due`, already in `ORDER BY` order (no sort, so it stops
///   after `LIMIT` rows), and its "older pending row for the same check and
///   channel?" subquery goes through the check's own flips (`flips_check_id`)
///   and their outbox rows (`outbox_flip`). A form that ranks or sorts every
///   due row (a window function, a temp B-tree) is what this test rejects.
/// - Listing the channels with a due row costs one index seek per channel.
///
/// The SQL is copied from `outbox::due` and `outbox::due_in_channel` (only
/// the select list is shortened).
#[tokio::test]
async fn outbox_due_uses_indexes() {
    let (pool, _d) = test_pool().await;
    let plan = plan_of(
        &pool,
        "EXPLAIN QUERY PLAN SELECT o.id, f.check_id, c.name, ch.name
           FROM outbox o INDEXED BY outbox_channel_due
           JOIN flips f ON f.id = o.flip_id
           JOIN checks c ON c.id = f.check_id
           JOIN channels ch ON ch.id = o.channel_id
           WHERE o.channel_id = ? AND o.state = 'pending' AND o.next_attempt_at <= ?
             AND NOT EXISTS (
               SELECT 1 FROM flips older_f
               CROSS JOIN outbox older INDEXED BY outbox_flip ON older.flip_id = older_f.id
               WHERE older_f.check_id = f.check_id AND older.channel_id = o.channel_id
                 AND older.state = 'pending' AND older.id < o.id)
           ORDER BY o.next_attempt_at, o.id
           LIMIT 10"
            .to_string(),
    )
    .await;
    assert!(
        plan.contains(
            "SEARCH o USING INDEX outbox_channel_due (channel_id=? AND state=? AND next_attempt_at<?)"
        ),
        "{plan}"
    );
    assert!(plan.contains("flips_check_id (check_id=?)"), "{plan}");
    assert!(
        plan.contains("outbox_flip (flip_id=? AND rowid<?)"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN"), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");

    let plan = plan_of(
        &pool,
        "EXPLAIN QUERY PLAN SELECT id FROM (
             SELECT ch.id,
                    (SELECT MIN(o.next_attempt_at) FROM outbox o
                     WHERE o.channel_id = ch.id AND o.state = 'pending'
                       AND o.next_attempt_at <= ?) AS oldest
             FROM channels ch)
           WHERE oldest IS NOT NULL
           ORDER BY oldest, id"
            .to_string(),
    )
    .await;
    // The channels table is small and read whole; the outbox only by seeks.
    assert!(
        plan.contains("SEARCH o USING COVERING INDEX outbox_channel_due"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN o"), "{plan}");
}

#[tokio::test]
async fn load_all_skips_unreadable_rows() {
    let (pool, _d) = test_pool().await;
    let mk = |name: &str| {
        Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            name,
            period_secs(300),
            Duration::seconds(60),
            t0(),
        )
    };
    let good = mk("good");
    let bad = mk("bad");
    checks::insert(&pool, &good).await.unwrap();
    checks::insert(&pool, &bad).await.unwrap();
    let bad_id = bad.id.to_string();
    sqlx::query!(
        "UPDATE checks SET schedule_kind = 'cron', cron_expr = 'not a cron' WHERE id = ?",
        bad_id
    )
    .execute(&pool)
    .await
    .unwrap();

    let loaded = checks::load_all(&pool).await.unwrap();
    assert_eq!(loaded.checks, vec![good]);
    assert_eq!(loaded.unreadable.len(), 1);
    assert_eq!(loaded.unreadable[0].0, bad_id);
}

/// Values no API accepts, written by hand or by a bad restore, must not panic
/// the startup load (chrono panics on a `Duration` it cannot hold, and the
/// scheduler's `after + period` would overflow): such rows are unreadable.
/// A link to a channel id that is not a UUID is skipped, not fatal.
#[tokio::test]
async fn load_all_survives_out_of_range_rows_and_bad_links() {
    let (pool, _d) = test_pool().await;
    let mk = |name: &str| {
        Check::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            name,
            period_secs(300),
            Duration::seconds(60),
            t0(),
        )
    };
    let good = mk("good");
    checks::insert(&pool, &good).await.unwrap();
    let mut bad_ids = Vec::new();
    for (period, grace) in [
        (i64::MAX, 60),
        (0, 60),
        (-5, 60),
        (300, i64::MAX),
        (300, -1),
    ] {
        let c = mk("bad");
        checks::insert(&pool, &c).await.unwrap();
        let id = c.id.to_string();
        sqlx::query!(
            "UPDATE checks SET period_secs = ?, grace_secs = ? WHERE id = ?",
            period,
            grace,
            id
        )
        .execute(&pool)
        .await
        .unwrap();
        bad_ids.push(id);
    }
    // A corrupt link: the foreign key is switched off on this one connection
    // so the row can exist at all.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .unwrap();
    let good_id = good.id.to_string();
    sqlx::query!(
        "INSERT INTO check_channels (check_id, channel_id) VALUES (?, 'not-a-uuid')",
        good_id
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);

    let loaded = checks::load_all(&pool).await.unwrap();
    assert_eq!(loaded.checks, vec![good]);
    let mut unreadable: Vec<String> = loaded.unreadable.into_iter().map(|(id, _)| id).collect();
    unreadable.sort();
    bad_ids.sort();
    assert_eq!(unreadable, bad_ids);
}

/// SHA-256 of `migrations/0001_init.sql` as released. Update only before v0.1.0 is
/// tagged; after that, never.
const MIGRATION_0001_SHA256: &str =
    "e1f0b018d44262a9063b56d775ade5da3b55e23e60c7b1e31351c3f4b64228eb";

/// sqlx stores a checksum of every applied migration and refuses to start when it no
/// longer matches, so editing a released migration breaks every existing database.
/// This test turns that into a failure at review time instead of at upgrade time.
#[test]
fn migration_0001_is_frozen() {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(include_bytes!("../../migrations/0001_init.sql"));
    // Hex-encode by hand: one `{:02x}` per byte, so no extra dependency is needed.
    let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        actual, MIGRATION_0001_SHA256,
        "0001 is released and frozen; add migrations/0002_<name>.sql instead \
         (actual hash: {actual}; before the v0.1.0 tag only, update MIGRATION_0001_SHA256 to it)"
    );
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn backup_creates_a_consistent_copy() {
    let (pool, dir) = test_pool().await;
    channels::insert(&pool, &webhook("hook")).await.unwrap();
    channels::insert(&pool, &webhook("hook2")).await.unwrap();
    let dest = dir.path().join("copy.db");

    backup_to(&pool, &dest).await.unwrap();

    // Open the copy the way `ferroping backup` opens the source: no migrations.
    let copy = open_existing(&dest).await.unwrap();
    for table in ["checks", "channels", "pings", "flips", "outbox", "settings"] {
        assert_eq!(
            count(&copy, table).await,
            count(&pool, table).await,
            "{table}"
        );
    }
    assert_eq!(count(&copy, "channels").await, 2);
    let verdict: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&copy)
        .await
        .unwrap();
    assert_eq!(verdict, "ok");
}

#[tokio::test]
async fn backup_refuses_existing_destination() {
    let (pool, dir) = test_pool().await;
    let dest = dir.path().join("copy.db");
    std::fs::write(&dest, b"precious").unwrap();
    assert!(backup_to(&pool, &dest).await.is_err());
    // Even an empty file is refused, and nothing is overwritten.
    assert_eq!(std::fs::read(&dest).unwrap(), b"precious");
    let empty = dir.path().join("empty.db");
    std::fs::write(&empty, b"").unwrap();
    assert!(backup_to(&pool, &empty).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn backup_destination_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let (pool, dir) = test_pool().await;
    let dest = dir.path().join("copy.db");
    backup_to(&pool, &dest).await.unwrap();
    let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn open_existing_refuses_a_missing_file_and_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("sub").join("ferroping.db");
    assert!(open_existing(&missing).await.is_err());
    assert!(!dir.path().join("sub").exists());
}

#[tokio::test]
async fn open_existing_does_not_migrate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    // A database file with no ferroping schema at all.
    {
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let p = SqlitePool::connect_with(opts).await.unwrap();
        sqlx::query("CREATE TABLE x (a INTEGER)")
            .execute(&p)
            .await
            .unwrap();
        p.close().await;
    }
    let pool = open_existing(&path).await.unwrap();
    let tables: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'checks'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(tables, 0, "backup must never migrate the source");
}

#[tokio::test]
async fn failed_backup_removes_the_partial_destination() {
    let (pool, dir) = test_pool().await;
    let dest = dir.path().join("copy.db");
    // A closed pool makes VACUUM INTO fail after DEST was created.
    pool.close().await;
    assert!(backup_to(&pool, &dest).await.is_err());
    assert!(!dest.exists());
}

// ---- Migration 0002: ping numbers and integer columns ----

/// A database with only migration 0001 applied, as a v0.1 server left it.
/// `run_to(1, …)` stops after the first migration, so a later full `run`
/// applies exactly 0002 (and anything after it) to the rows we insert here.
async fn pool_at_0001() -> (SqlitePool, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let opts = tuned_options(&dir.path().join("t.db"), DEFAULT_CACHE_MB).create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(SHARED_CONNECTIONS + 1)
        .connect_with(opts)
        .await
        .unwrap();
    sqlx::migrate!("./migrations")
        .run_to(1, &pool)
        .await
        .unwrap();
    (pool, dir)
}

async fn migrate_all(pool: &SqlitePool) {
    sqlx::migrate!("./migrations").run(pool).await.unwrap();
}

/// A check stored with the given `n_pings`, as 0001 knows it.
async fn old_check(pool: &SqlitePool, n_pings: i64) -> Check {
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "old",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(pool, &c).await.unwrap();
    sqlx::query("UPDATE checks SET n_pings = ? WHERE id = ?")
        .bind(n_pings)
        .bind(c.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    c
}

/// One ping row in the 0001 format (all text), inserted with an explicit id.
struct OldPing {
    table: &'static str,
    id: i64,
    kind: &'static str,
    exit_code: Option<i64>,
    rid: Option<&'static str>,
    at: &'static str,
    method: &'static str,
    remote_addr: Option<&'static str>,
    body: &'static str,
}

async fn insert_old_ping(pool: &SqlitePool, check: &Check, p: &OldPing) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {} (id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms) \
         VALUES (?, (SELECT seq FROM checks WHERE id = ?), ?, ?, ?, ?, ?, ?, 'curl/8', ?, 5)",
        p.table
    )))
    .bind(p.id)
    .bind(check.id.to_string())
    .bind(p.kind)
    .bind(p.exit_code)
    .bind(p.rid)
    .bind(p.at)
    .bind(p.method)
    .bind(p.remote_addr)
    .bind(p.body)
    .execute(pool)
    .await
    .unwrap();
}

/// Three rows already merged into `pings_main`, two still staged in `pings_new`.
fn old_pings() -> Vec<OldPing> {
    let p = |table, id, kind, exit_code, rid, at, method, remote_addr, body| OldPing {
        table,
        id,
        kind,
        exit_code,
        rid,
        at,
        method,
        remote_addr,
        body,
    };
    vec![
        p(
            "pings_main",
            1,
            "success",
            None,
            None,
            "2026-12-04T10:11:12.345Z",
            "GET",
            Some("192.0.2.7"),
            "",
        ),
        p(
            "pings_main",
            2,
            "exit_code",
            Some(7),
            Some("r1"),
            "2026-12-04T10:11:13.999Z",
            "HEAD",
            Some("2001:db8::1:2:34"),
            "",
        ),
        p(
            "pings_main",
            3,
            "start",
            None,
            Some("r2"),
            "2026-12-04T10:11:14.000Z",
            "POST",
            None,
            "hello",
        ),
        p(
            "pings_new",
            4,
            "fail",
            None,
            None,
            "2026-12-04T10:11:15.001Z",
            "GET",
            Some("10.0.0.1"),
            "",
        ),
        p(
            "pings_new",
            5,
            "log",
            None,
            None,
            "2026-12-31T23:59:59.500Z",
            "POST",
            Some("::1"),
            "a log line",
        ),
    ]
}

#[tokio::test]
async fn migration_0002_keeps_every_ping() {
    let (pool, _d) = pool_at_0001().await;
    let c = old_check(&pool, 5).await;
    for p in old_pings() {
        insert_old_ping(&pool, &c, &p).await;
    }
    migrate_all(&pool).await;

    type Row = (i64, i64, i64, Option<i64>, i64, i64, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, n, kind, exit_code, received_at, method, body FROM pings ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    // ids unchanged, numbers count down from n_pings for the newest.
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(
        rows.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    // Exact milliseconds (fixture time 2026-12-04T10:11:12.345Z).
    assert_eq!(rows[0].4, 1_796_379_072_345);
    assert_eq!(rows[1].4, 1_796_379_073_999);
    assert_eq!(rows[2].4, 1_796_379_074_000);
    assert_eq!(rows[3].4, 1_796_379_075_001);
    assert_eq!(
        rows[4].4,
        pings::ms(
            Utc.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap() + Duration::milliseconds(500)
        )
    );
    // Kind codes (0 success, 1 start, 2 fail, 3 log, 4 exit_code) and exit codes.
    assert_eq!(
        rows.iter().map(|r| r.2).collect::<Vec<_>>(),
        vec![0, 4, 1, 2, 3]
    );
    assert_eq!(rows[1].3, Some(7));
    assert_eq!(rows[0].3, None);
    // Method codes (0 GET, 1 HEAD, 2 POST) and bodies.
    assert_eq!(
        rows.iter().map(|r| r.5).collect::<Vec<_>>(),
        vec![0, 1, 2, 0, 2]
    );
    assert_eq!(rows[2].6, "hello");
    assert_eq!(rows[4].6, "a log line");
    assert_eq!(rows[0].6, "");

    // Everything was copied into pings_main; nothing left staged.
    assert_eq!(count(&pool, "pings_main").await, 5);
    assert_eq!(count(&pool, "pings_new").await, 0);
    // The AUTOINCREMENT continues above the largest id.
    let next: i64 = sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'pings_new'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(next >= rows.last().unwrap().0, "{next}");
    // The 6.2 indexes exist and the old one is gone.
    let idx: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name IN ('pings_main', 'pings_new') \
         AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(idx, vec!["pings_main_check_n", "pings_new_check_n"]);
    let verdict: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(verdict, "ok");
    let fk: Vec<(String, i64, String, i64)> = sqlx::query_as("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(fk.is_empty(), "{fk:?}");
}

/// `n_pings` lower than the stored rows (a hand edit, a restore): the numbers
/// go to zero and below but stay distinct, so the unique index accepts them.
#[tokio::test]
async fn migration_0002_survives_low_n_pings() {
    let (pool, _d) = pool_at_0001().await;
    let c = old_check(&pool, 1).await;
    for p in old_pings().into_iter().take(3) {
        insert_old_ping(&pool, &c, &p).await;
    }
    migrate_all(&pool).await;
    let ns: Vec<i64> = sqlx::query_scalar("SELECT n FROM pings ORDER BY id DESC")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ns, vec![1, 0, -1]);
}

/// Two checks whose pings interleave by id, in both old tables: each check is
/// numbered on its own (newest = its n_pings), and every id keeps its row.
#[tokio::test]
async fn migration_0002_numbers_each_check_separately() {
    let (pool, _d) = pool_at_0001().await;
    let a = old_check(&pool, 10).await;
    let b = old_check(&pool, 3).await;
    let rows = old_pings();
    // ids 1..=5: a, b, a, b, a (pings_main for 1-3, pings_new for 4-5).
    for (i, p) in rows.iter().enumerate() {
        let check = if i % 2 == 0 { &a } else { &b };
        insert_old_ping(&pool, check, p).await;
    }
    migrate_all(&pool).await;
    let got: Vec<(i64, String, i64, String)> = sqlx::query_as(
        "SELECT p.id, c.id, p.n, p.body FROM pings p JOIN checks c ON c.seq = p.check_seq ORDER BY p.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let (a, b) = (a.id.to_string(), b.id.to_string());
    let want: Vec<(i64, String, i64, String)> = vec![
        (1, a.clone(), 8, rows[0].body.into()),
        (2, b.clone(), 2, rows[1].body.into()),
        (3, a.clone(), 9, rows[2].body.into()),
        (4, b, 3, rows[3].body.into()),
        (5, a, 10, rows[4].body.into()),
    ];
    assert_eq!(got, want);
}

/// An unknown kind cannot be mapped to a code: the NOT NULL column aborts the
/// whole migration, and the 0001 tables stay as they were.
#[tokio::test]
async fn migration_0002_refuses_an_unknown_kind() {
    let (pool, _d) = pool_at_0001().await;
    let c = old_check(&pool, 1).await;
    let mut p = old_pings().remove(0);
    p.kind = "bogus";
    insert_old_ping(&pool, &c, &p).await;
    let err = sqlx::migrate!("./migrations").run(&pool).await;
    assert!(err.is_err(), "migration must fail");
    let kind: String = sqlx::query_scalar("SELECT kind FROM pings_main")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kind, "bogus", "0001 data untouched");
}

/// The API and dashboard read the same pings after the upgrade, and a ping
/// written afterwards stores its address as raw bytes yet reads back as text.
#[tokio::test]
async fn migration_0002_reads_the_same_pings() {
    use crate::domain::model::PingKind;
    use crate::domain::state::{PingRecord, RuntimeSnapshot};
    use crate::tasks::writer::{WriteEvent, write_batch};

    let (pool, _d) = pool_at_0001().await;
    let c = old_check(&pool, 5).await;
    let olds = old_pings();
    for p in &olds {
        insert_old_ping(&pool, &c, p).await;
    }
    // What 0001's reader returned for these rows, newest first.
    let expected: Vec<PingRecord> = olds
        .iter()
        .rev()
        .map(|p| PingRecord {
            check_id: c.id,
            n: 0, // not compared: 0001 had no numbers
            kind: PingKind::from_parts(p.kind, p.exit_code).unwrap(),
            rid: p.rid.map(String::from),
            at: parse_ts(p.at).unwrap(),
            method: p.method.into(),
            remote_addr: p.remote_addr.map(String::from),
            user_agent: Some("curl/8".into()),
            body: p.body.into(),
            duration_ms: Some(5),
        })
        .collect();
    migrate_all(&pool).await;

    let got = pings::list_for_check(&pool, c.id, 10).await.unwrap();
    let strip = |v: &[PingRecord]| {
        v.iter()
            .map(|p| PingRecord { n: 0, ..p.clone() })
            .collect::<Vec<_>>()
    };
    assert_eq!(strip(&got), expected);
    assert_eq!(
        got.iter().map(|p| p.n).collect::<Vec<_>>(),
        vec![5, 4, 3, 2, 1]
    );

    // A new ping after the upgrade: number 6, address stored as 16 raw bytes.
    let at = t0() + Duration::days(3) + Duration::milliseconds(7);
    let mut snap = RuntimeSnapshot::from(&c);
    snap.n_pings = 6;
    let record = PingRecord {
        check_id: c.id,
        n: 6,
        kind: PingKind::Success,
        rid: None,
        at,
        method: "GET".into(),
        remote_addr: Some("2001:db8::1:2:34".into()),
        user_agent: None,
        body: String::new(),
        duration_ms: None,
    };
    write_batch(
        &pool,
        &[WriteEvent::Ping {
            record: record.clone(),
            snapshot: snap,
            flip: None,
        }],
    )
    .await
    .unwrap();
    let types: Vec<String> =
        sqlx::query_scalar("SELECT typeof(remote_addr) FROM pings WHERE id IN (2, 6) ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(types, vec!["text", "blob"]);
    let got = pings::list_for_check(&pool, c.id, 10).await.unwrap();
    assert_eq!(got.len(), 6);
    assert_eq!(got[0], record);
    assert_eq!(got[0].remote_addr.as_deref(), Some("2001:db8::1:2:34"));
    assert_eq!(got[4].remote_addr.as_deref(), Some("2001:db8::1:2:34"));
}

/// A staged ping whose `(check_seq, n)` already exists replaces the stored row,
/// id included, and is counted; the merge never fails on it.
#[tokio::test]
async fn merge_conflict_replaces_and_counts() {
    let (pool, _d) = test_pool().await;
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "x",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    let ins = |table: &'static str, id: i64, n: i64, body: &'static str| {
        let pool = pool.clone();
        let check = c.id.to_string();
        async move {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {table} (id, check_seq, n, kind, received_at, method, body) \
                 VALUES (?, (SELECT seq FROM checks WHERE id = ?), ?, 0, 1000, 0, ?)"
            )))
            .bind(id)
            .bind(check)
            .bind(n)
            .bind(body)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    ins("pings_main", 10, 7, "old").await;
    ins("pings_main", 11, 8, "kept").await;
    ins("pings_new", 20, 7, "new").await;
    ins("pings_new", 21, 9, "plain").await;
    // The same number staged twice: the later one (higher id) wins.
    ins("pings_new", 22, 9, "plain again").await;

    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    assert_eq!(stats.conflicts, 2);
    assert_eq!(stats.moved, 3);
    let rows: Vec<(i64, i64, String)> =
        sqlx::query_as("SELECT id, n, body FROM pings_main ORDER BY n")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            (20, 7, "new".to_string()),
            (11, 8, "kept".to_string()),
            (22, 9, "plain again".to_string())
        ]
    );
    assert_eq!(count(&pool, "pings_new").await, 0);
    // A merge with nothing staged moves and counts nothing.
    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    assert_eq!((stats.moved, stats.conflicts), (0, 0));
}

/// A staged ping that conflicts with a stored one but falls outside the newest
/// K is neither copied nor counted: the conflict count stays exact.
#[tokio::test]
async fn merge_conflict_outside_k_is_not_counted() {
    let (pool, _d) = test_pool().await;
    let seq = merge_check(&pool).await;
    sqlx::query(
        "INSERT INTO pings_main (id, check_seq, n, kind, received_at, method, body) \
         VALUES (10, ?, 7, 0, 1000, 0, 'old')",
    )
    .bind(seq)
    .execute(&pool)
    .await
    .unwrap();
    for n in [7, 8, 9, 10] {
        stage(&pool, seq, n).await;
    }
    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 2)
        .await
        .unwrap();
    assert_eq!((stats.moved, stats.conflicts), (2, 0));
    assert_eq!(ns(&pool, seq).await, vec![9, 10]);
}

/// The recent-pings read is newest first by ping number, across both tables:
/// merged pings in `pings_main` and pings still staged in `pings_new`.
#[tokio::test]
async fn recent_pings_newest_first_across_both_tables() {
    let (pool, _d) = test_pool().await;
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "order",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    let seq: i64 = sqlx::query_scalar("SELECT seq FROM checks WHERE id = ?")
        .bind(c.id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    for n in 1..=3 {
        stage(&pool, seq, n).await;
    }
    let mut conn = pool.acquire().await.unwrap();
    pings::merge_staged(&mut conn, 100).await.unwrap();
    drop(conn);
    for n in 4..=5 {
        stage(&pool, seq, n).await;
    }
    let got: Vec<i64> = pings::list_for_check(&pool, c.id, 4)
        .await
        .unwrap()
        .iter()
        .map(|p| p.n)
        .collect();
    assert_eq!(got, vec![5, 4, 3, 2]);
}

// --- The trimming merge -----------------------------------------------------

/// A new check; returns its `seq`, the key pings use.
async fn merge_check(pool: &SqlitePool) -> i64 {
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "m",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(pool, &c).await.unwrap();
    sqlx::query_scalar("SELECT seq FROM checks WHERE id = ?")
        .bind(c.id.to_string())
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Stage ping number `n` of a check, the way the writer does (into `pings_new`).
async fn stage(pool: &SqlitePool, seq: i64, n: i64) {
    sqlx::query(
        "INSERT INTO pings_new (check_seq, n, kind, received_at, method, body) \
         VALUES (?, ?, 0, 1000, 0, '')",
    )
    .bind(seq)
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

/// The ping numbers a check has, merged or staged, in order.
async fn ns(pool: &SqlitePool, seq: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT n FROM pings WHERE check_seq = ? ORDER BY n")
        .bind(seq)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn merge_keeps_newest_k_per_check() {
    let (pool, _d) = test_pool().await;
    let mut seqs = Vec::new();
    for _ in 0..3 {
        let seq = merge_check(&pool).await;
        for n in 1..=5 {
            stage(&pool, seq, n).await;
        }
        seqs.push(seq);
    }
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    for &seq in &seqs {
        for n in 6..=7 {
            stage(&pool, seq, n).await;
        }
    }
    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 3)
        .await
        .unwrap();
    assert_eq!(stats.moved, 6);
    for &seq in &seqs {
        assert_eq!(ns(&pool, seq).await, vec![5, 6, 7]);
    }
    assert_eq!(count(&pool, "pings_new").await, 0);
}

/// Pinged more than K times between merges: only the newest K are copied.
#[tokio::test]
async fn merge_hot_check_keeps_newest_k() {
    let (pool, _d) = test_pool().await;
    let seq = merge_check(&pool).await;
    for n in 1..=10 {
        stage(&pool, seq, n).await;
    }
    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 3)
        .await
        .unwrap();
    assert_eq!(stats.moved, 3);
    assert_eq!(ns(&pool, seq).await, vec![8, 9, 10]);
    assert_eq!(count(&pool, "pings_new").await, 0);
}

/// K changes between merges: each merge keeps the newest K of the current K,
/// with no number missing inside that window.
#[tokio::test]
async fn merge_after_k_change_keeps_newest() {
    let (pool, _d) = test_pool().await;
    let seq = merge_check(&pool).await;
    for n in 1..=6 {
        stage(&pool, seq, n).await;
    }
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 5)
        .await
        .unwrap();
    assert_eq!(ns(&pool, seq).await, vec![2, 3, 4, 5, 6]);
    stage(&pool, seq, 7).await;
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 2)
        .await
        .unwrap();
    assert_eq!(ns(&pool, seq).await, vec![6, 7]);
    // K raised again: the window 6..=9 is whole (6 and 7 were kept).
    stage(&pool, seq, 8).await;
    stage(&pool, seq, 9).await;
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 4)
        .await
        .unwrap();
    assert_eq!(ns(&pool, seq).await, vec![6, 7, 8, 9]);
}

/// Lowering K trims a check at its next merge only: a check with nothing
/// staged keeps all its rows.
#[tokio::test]
async fn merge_untouched_check_keeps_rows() {
    let (pool, _d) = test_pool().await;
    let (a, b) = (merge_check(&pool).await, merge_check(&pool).await);
    for n in 1..=5 {
        stage(&pool, a, n).await;
        stage(&pool, b, n).await;
    }
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    stage(&pool, a, 6).await;
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 2)
        .await
        .unwrap();
    assert_eq!(ns(&pool, a).await, vec![5, 6]);
    assert_eq!(ns(&pool, b).await, vec![1, 2, 3, 4, 5]);
}

/// More staged checks than two groups: every group is trimmed and copied.
#[tokio::test]
async fn merge_spans_several_groups() {
    const CHECKS: usize = 2_500;
    const { assert!(CHECKS > 2 * pings::MERGE_GROUP_CHECKS) };
    let (pool, _d) = test_pool().await;
    for _ in 0..CHECKS {
        merge_check(&pool).await;
    }
    let stage_all = |n: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO pings_new (check_seq, n, kind, received_at, method, body) \
                 SELECT seq, ?, 0, 1000, 0, '' FROM checks ORDER BY seq",
            )
            .bind(n)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    stage_all(1).await;
    stage_all(2).await;
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    assert_eq!(count(&pool, "pings_main").await, 2 * CHECKS as i64);
    stage_all(3).await;
    let stats = pings::merge_staged(&mut pool.acquire().await.unwrap(), 1)
        .await
        .unwrap();
    assert_eq!(stats.moved, CHECKS as u64);
    assert_eq!(count(&pool, "pings_main").await, CHECKS as i64);
    let not_newest: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pings_main WHERE n <> 3")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(not_newest, 0);
}

/// A check deleted while its pings are staged: the cascade removed them, the
/// merge succeeds and leaves nothing for it.
#[tokio::test]
async fn merge_skips_deleted_check() {
    let (pool, _d) = test_pool().await;
    let c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "gone",
        period_secs(300),
        Duration::seconds(60),
        t0(),
    );
    checks::insert(&pool, &c).await.unwrap();
    let gone: i64 = sqlx::query_scalar("SELECT seq FROM checks WHERE id = ?")
        .bind(c.id.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
    let kept = merge_check(&pool).await;
    for n in 1..=4 {
        stage(&pool, gone, n).await;
        stage(&pool, kept, n).await;
    }
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 100)
        .await
        .unwrap();
    stage(&pool, gone, 5).await;
    stage(&pool, kept, 5).await;
    checks::delete(&pool, c.id).await.unwrap();
    pings::merge_staged(&mut pool.acquire().await.unwrap(), 3)
        .await
        .unwrap();
    assert!(ns(&pool, gone).await.is_empty());
    assert_eq!(ns(&pool, kept).await, vec![3, 4, 5]);
}

/// The `detail` lines of a merge statement's query plan, run on `conn` (the
/// one that holds `temp.merge_max`).
async fn merge_plan(conn: &mut sqlx::SqliteConnection, sql: &'static str) -> Vec<String> {
    let rows: Vec<(i64, i64, i64, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
            .bind(100i64)
            .bind(1i64)
            .bind(1000i64)
            .fetch_all(conn)
            .await
            .unwrap();
    rows.into_iter().map(|r| r.3).collect()
}

/// Whether a plan reads every row of `table` (named by its alias).
fn scans(plan: &[String], alias: &str) -> bool {
    let full = format!("SCAN {alias}");
    plan.iter()
        .any(|l| *l == full || l.starts_with(&format!("{full} ")))
}

/// Both merge statements keep `merge_max` as the outer loop and range-search
/// the `(check_seq, n)` indexes: no full scan of either ping table.
#[tokio::test]
async fn merge_trim_and_insert_use_check_n_index() {
    let (pool, _d) = test_pool().await;
    // The temp table belongs to one connection, so plan on that connection.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query(pings::MERGE_MAX_SQL)
        .execute(&mut *conn)
        .await
        .unwrap();
    let trim = merge_plan(&mut conn, pings::MERGE_TRIM_SQL).await;
    assert!(
        trim.iter().any(|l| l.contains("pings_main_check_n")),
        "{trim:?}"
    );
    assert!(
        !scans(&trim, "m") && !scans(&trim, "pings_main"),
        "{trim:?}"
    );
    // The INSERT reads pings_new; pings_main is only probed by ON CONFLICT
    // through its unique (check_seq, n) index, which the plan does not list.
    let insert = merge_plan(&mut conn, pings::MERGE_INSERT_SQL).await;
    assert!(
        insert.iter().any(|l| l.contains("pings_new_check_n")),
        "{insert:?}"
    );
    assert!(
        !scans(&insert, "p") && !scans(&insert, "pings_new"),
        "{insert:?}"
    );
    // Rows already come in (check_seq, n, id) order: no sort step.
    assert!(
        !insert.iter().any(|l| l.contains("TEMP B-TREE")),
        "{insert:?}"
    );
}

#[test]
fn pending_migrations_counts_unapplied() {
    // Count the files instead of hard-coding, so adding a migration
    // does not break this test.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let files = std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "sql")
        })
        .count();
    assert_eq!(pending_migrations(&[]), files);
    assert_eq!(pending_migrations(&[1]), files - 1);
}

/// Why the merge takes the write lock up front. In WAL mode a deferred
/// transaction that read first and writes later cannot wait for the lock: if
/// another connection committed in between, its snapshot is stale and the
/// write fails at once with SQLITE_BUSY_SNAPSHOT (517); `busy_timeout` does not
/// apply. This pins that SQLite behaviour, the cause of merge failures seen
/// under load while retention committed.
#[tokio::test]
async fn deferred_read_then_write_fails_after_another_commit() {
    let (pool, _d) = test_pool().await;
    let seq = merge_check(&pool).await;
    let mut a = pool.acquire().await.unwrap();
    let mut b = pool.acquire().await.unwrap();
    sqlx::query("BEGIN").execute(&mut *a).await.unwrap();
    let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pings_new")
        .fetch_one(&mut *a)
        .await
        .unwrap();
    stage_on(&mut b, seq, 1).await;
    let err = sqlx::query("DELETE FROM pings_main")
        .execute(&mut *a)
        .await
        .unwrap_err();
    let code = err.as_database_error().and_then(|e| e.code()).unwrap();
    assert_eq!(code, "517", "{err}");
    sqlx::query("ROLLBACK").execute(&mut *a).await.unwrap();
}

/// Stage ping `n` on a given connection (autocommit).
async fn stage_on(conn: &mut sqlx::SqliteConnection, seq: i64, n: i64) {
    sqlx::query(
        "INSERT INTO pings_new (check_seq, n, kind, received_at, method, body) \
         VALUES (?, ?, 0, 1000, 0, '')",
    )
    .bind(seq)
    .bind(n)
    .execute(conn)
    .await
    .unwrap();
}

/// A merge started while another connection holds the write lock waits for it
/// (`busy_timeout`) instead of failing, and then merges everything.
#[tokio::test]
async fn merge_waits_for_another_writer() {
    let (pool, _d) = test_pool().await;
    let seq = merge_check(&pool).await;
    for n in 1..=3 {
        stage(&pool, seq, n).await;
    }
    let mut other = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *other)
        .await
        .unwrap();
    stage_on(&mut other, seq, 4).await;
    let merge = tokio::spawn({
        let pool = pool.clone();
        async move { pings::merge_staged(&mut pool.acquire().await.unwrap(), 100).await }
    });
    // Let the merge start and run into the held lock, then release it.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    if merge.is_finished() {
        panic!("the merge did not wait: {:?}", merge.await.unwrap());
    }
    sqlx::query("COMMIT").execute(&mut *other).await.unwrap();
    let stats = merge.await.unwrap().expect("merge waits, then succeeds");
    assert_eq!(stats.moved, 4);
    assert_eq!(ns(&pool, seq).await, vec![1, 2, 3, 4]);
    assert_eq!(count(&pool, "pings_new").await, 0);
}
