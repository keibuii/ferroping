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
        "INSERT INTO pings (check_seq, kind, received_at, method) VALUES ((SELECT seq FROM checks WHERE id = ?), 'success', ?, 'GET')",
    )
    .bind(c.id.to_string())
    .bind(ts(t0()))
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
    for (i, kind) in ["start", "success"].iter().enumerate() {
        sqlx::query("INSERT INTO pings (check_seq, kind, received_at, method, body) VALUES ((SELECT seq FROM checks WHERE id = ?), ?, ?, 'POST', 'hi')")
            .bind(c.id.to_string())
            .bind(kind)
            .bind(ts(t0() + Duration::seconds(i as i64)))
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
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_index_info('pings_check')")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(cols, vec!["check_seq", "id"]);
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
/// per-check index on the big table, never scan it.
#[tokio::test]
async fn recent_pings_read_uses_the_index() {
    let (pool, _d) = test_pool().await;
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT kind FROM pings \
         WHERE check_seq = (SELECT seq FROM checks WHERE id = ?) ORDER BY id DESC LIMIT ?",
    )
    .bind("x")
    .bind(50i64)
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan: Vec<String> = rows.into_iter().map(|r| r.3).collect();
    let plan = plan.join(" | ");
    assert!(plan.contains("pings_check"), "{plan}");
    assert!(!plan.contains("SCAN pings_main"), "{plan}");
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
