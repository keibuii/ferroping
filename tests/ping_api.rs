mod common;

use std::time::Duration;

use common::{TestApp, eventually};
use ferroping::app::WriterMode;
use ferroping::domain::model::Status;

const T: Duration = Duration::from_secs(3);

#[tokio::test]
async fn success_ping_returns_ok_and_marks_up() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "OK");
    assert_eq!(app.state.registry.get(&id).unwrap().status, Status::Up);
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    let row: (String, i64) = sqlx::query_as("SELECT status, n_pings FROM checks")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(row, ("up".to_string(), 1));
}

#[tokio::test]
async fn all_variants_route_correctly() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    for suffix in ["/start", "/fail", "/log", "/0", "/7?rid=x"] {
        let res = app
            .client
            .get(app.url(&format!("/ping/{key}{suffix}")))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{suffix}");
    }
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 5
    })
    .await;
    let rows: Vec<(i64, Option<i64>, Option<String>)> =
        sqlx::query_as("SELECT kind, exit_code, rid FROM pings ORDER BY id")
            .fetch_all(&app.state.pool)
            .await
            .unwrap();
    // Stored kind codes: 1 start, 2 fail, 3 log, 4 exit_code.
    let kinds: Vec<i64> = rows.iter().map(|r| r.0).collect();
    assert_eq!(kinds, [1, 2, 3, 4, 4]);
    assert_eq!(rows[3].1, Some(0));
    assert_eq!(rows[4].1, Some(7));
    assert_eq!(rows[4].2.as_deref(), Some("x"));
}

#[tokio::test]
async fn head_and_post_are_accepted() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let url = app.url(&format!("/ping/{key}"));
    assert_eq!(app.client.head(&url).send().await.unwrap().status(), 200);
    assert_eq!(
        app.client
            .post(&url)
            .body("x")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(app.state.registry.get(&id).unwrap().n_pings, 2);
}

#[tokio::test]
async fn post_body_is_stored_truncated() {
    let app = TestApp::spawn(|c| c.ping_body_limit = 16).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let body = "é".repeat(50); // 100 bytes, multi-byte chars
    app.client
        .post(app.url(&format!("/ping/{key}/log")))
        .body(body)
        .send()
        .await
        .unwrap();
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    let stored: String = sqlx::query_scalar("SELECT body FROM pings")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), 16);
    assert_eq!(stored, "é".repeat(8));
}

#[tokio::test]
async fn unknown_and_garbage_ids_are_404() {
    let app = TestApp::spawn(|_| {}).await;
    for path in [
        format!("/ping/{}", uuid::Uuid::new_v4()),
        "/ping/not-a-uuid".to_string(),
    ] {
        let res = app.client.get(app.url(&path)).send().await.unwrap();
        assert_eq!(res.status(), 404, "{path}");
        assert_eq!(res.text().await.unwrap(), "not found");
    }
}

#[tokio::test]
async fn bad_action_is_400() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    for suffix in ["/256", "/-1", "/explode"] {
        let res = app
            .client
            .get(app.url(&format!("/ping/{key}{suffix}")))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400, "{suffix}");
    }
    assert_eq!(app.state.registry.get(&id).unwrap().n_pings, 0);
}

#[tokio::test]
async fn body_over_1mib_is_413() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let res = app
        .client
        .post(app.url(&format!("/ping/{key}")))
        .body(vec![b'a'; (1 << 20) + 1])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 413);
}

#[tokio::test]
async fn xff_from_untrusted_peer_is_ignored() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .header("X-Forwarded-For", "1.2.3.4")
        .send()
        .await
        .unwrap();
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    // The address is stored as its 4 raw bytes.
    let ip: Vec<u8> = sqlx::query_scalar("SELECT remote_addr FROM pings")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(ip, [127, 0, 0, 1]);
}

#[tokio::test]
async fn xff_from_trusted_peer_is_used() {
    let app = TestApp::spawn(|c| c.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()]).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .header("X-Forwarded-For", "1.2.3.4")
        .header("User-Agent", "cron/1.0")
        .send()
        .await
        .unwrap();
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    let row: (Vec<u8>, String) = sqlx::query_as("SELECT remote_addr, user_agent FROM pings")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(row, (vec![1, 2, 3, 4], "cron/1.0".to_string()));
}

#[tokio::test]
async fn full_queue_returns_503_and_does_not_mutate_state() {
    let dir = tempfile::tempdir().unwrap();
    let app = TestApp::spawn_in(dir, WriterMode::Paused, |c| c.writer_queue_capacity = 1).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let url = app.url(&format!("/ping/{key}"));
    assert_eq!(app.client.get(&url).send().await.unwrap().status(), 200);
    let res = app.client.get(&url).send().await.unwrap();
    assert_eq!(res.status(), 503);
    assert_eq!(res.headers()["retry-after"], "1");
    assert_eq!(app.state.registry.get(&id).unwrap().n_pings, 1);
}

/// The queue is bounded by bytes as well as events: a few big bodies must not
/// fill memory while the event count is still far below its limit.
#[tokio::test]
async fn byte_budget_sheds_large_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let app = TestApp::spawn_in(dir, WriterMode::Paused, |c| {
        c.writer_queue_bytes = 4096;
        c.ping_body_limit = 4096;
    })
    .await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let url = app.url(&format!("/ping/{key}"));
    let post = |len: usize| app.client.post(&url).body(vec![b'a'; len]).send();
    assert_eq!(post(3000).await.unwrap().status(), 200);
    let res = post(3000).await.unwrap();
    assert_eq!(res.status(), 503);
    assert_eq!(res.headers()["retry-after"], "1");
    // The refused ping left no trace, and the budget did not leak.
    assert_eq!(app.state.registry.get(&id).unwrap().n_pings, 1);
    assert_eq!(
        app.state
            .metrics
            .queued_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        3000
    );
    // An empty body costs no bytes, so it still fits.
    assert_eq!(post(0).await.unwrap().status(), 200);
}

/// A 503 means a client's ping was not recorded, so ferroping was impaired:
/// the moment is stored to hold back DOWN flips for one grace period.
#[tokio::test]
async fn queue_full_rejection_marks_impaired() {
    let dir = tempfile::tempdir().unwrap();
    let app = TestApp::spawn_in(dir, WriterMode::Paused, |c| c.writer_queue_capacity = 1).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let url = app.url(&format!("/ping/{key}"));
    assert_eq!(app.client.get(&url).send().await.unwrap().status(), 200);
    // The time is stored in whole milliseconds: keep startup's mark in an
    // earlier millisecond and compare at that resolution.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let before = chrono::Utc::now().timestamp_millis();
    let startup = app.state.metrics.impaired_at().timestamp_millis();
    assert!(startup < before, "only startup so far");
    let res = app.client.get(&url).send().await.unwrap();
    assert_eq!(res.status(), 503);
    let after = chrono::Utc::now().timestamp_millis();
    let at = app.state.metrics.impaired_at().timestamp_millis();
    assert!(
        before <= at && at <= after,
        "impaired_at {at} not in [{before}, {after}]"
    );
}

#[tokio::test]
async fn graceful_shutdown_flushes_queued_pings() {
    // K above the ping count: the merge on shutdown trims to K.
    let app = TestApp::spawn(|c| {
        c.writer_flush_ms = 60_000;
        c.pings_kept_per_check = 1_000;
    })
    .await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    for _ in 0..200 {
        app.client
            .get(app.url(&format!("/ping/{key}")))
            .send()
            .await
            .unwrap();
    }
    let pool = app.state.pool.clone();
    let dir = app.shutdown().await;
    assert!(pool.is_closed(), "shutdown closes the pool");
    // Read the file back with a fresh connection, as the next start would.
    let pool = ferroping::db::connect(&dir.path().join("ferroping.db"))
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pings")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 200);
}

#[tokio::test]
async fn repeated_rid_takes_the_first() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}/start?rid=a&rid=b&other=1")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    eventually(T, || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    let rid: Option<String> = sqlx::query_scalar("SELECT rid FROM pings")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(rid.as_deref(), Some("a"));
}
