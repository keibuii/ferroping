mod common;

use std::time::Duration;

use common::{TestApp, eventually};
use ferroping::app::WriterMode;
use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn hook_channel(app: &TestApp, url: &str) -> String {
    let res = app
        .client
        .post(app.url("/api/v1/channels"))
        .bearer_auth("test-key")
        .json(&json!({"name": "hook", "kind": "webhook", "config": {"url": url}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    res.json::<serde_json::Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn create(app: &TestApp, body: serde_json::Value) -> String {
    let res = app
        .client
        .post(app.url("/api/v1/checks"))
        .bearer_auth("test-key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    res.json::<serde_json::Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn restart_marks_overdue_check_down_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let a = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let ch = hook_channel(&a, &server.uri()).await;
    let id = create(&a, json!({"name": "job", "schedule": {"kind": "period", "period_secs": 60}, "grace_secs": 60, "channels": [ch]})).await;
    let key = a.ping_key(id.parse().unwrap());
    a.client
        .get(a.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    eventually(Duration::from_secs(3), || async {
        a.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    // The API refuses a period or grace under 60 s, so shorten them in the
    // database instead: the restart reloads the check from there, and this
    // test then needs only a 1 s wait for the check to be overdue.
    sqlx::query("UPDATE checks SET period_secs = 1, grace_secs = 0")
        .execute(&a.state.pool)
        .await
        .unwrap();
    let dir = a.shutdown().await;

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no alert while stopped"
    );

    let b = TestApp::spawn_in(dir, WriterMode::Normal, |c| c.allow_private_targets = true).await;
    eventually(Duration::from_secs(3), || async {
        server.received_requests().await.unwrap().len() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["status"], "down");
    assert_eq!(
        b.count("SELECT COUNT(*) FROM flips WHERE to_status = 'down'")
            .await,
        1
    );
}

#[tokio::test]
async fn restart_resends_pending_outbox_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let a = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let ch = hook_channel(&a, &server.uri()).await;
    let id = create(&a, json!({"name": "job", "channels": [ch]})).await;
    let dir = a.shutdown().await;

    // Simulate a crash right after a flip was committed but before it was sent.
    {
        let pool = ferroping::db::connect(&dir.path().join("ferroping.db"))
            .await
            .unwrap();
        let now = ferroping::db::ts(chrono::Utc::now());
        let flip_id = sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'deadline missed')")
            .bind(&id)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query("INSERT INTO outbox (flip_id, channel_id, next_attempt_at, updated_at) VALUES (?, ?, ?, ?)")
            .bind(flip_id)
            .bind(&ch)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    let b = TestApp::spawn_in(dir, WriterMode::Normal, |c| c.allow_private_targets = true).await;
    eventually(Duration::from_secs(3), || async {
        server.received_requests().await.unwrap().len() == 1
    })
    .await;
    eventually(Duration::from_secs(2), || async {
        b.count("SELECT COUNT(*) FROM outbox WHERE state = 'sent'")
            .await
            == 1
    })
    .await;
    let dir = b.shutdown().await;

    let _c = TestApp::spawn_in(dir, WriterMode::Normal, |c| c.allow_private_targets = true).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn metrics_exposes_counters() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    for _ in 0..3 {
        app.client
            .get(app.url(&format!("/ping/{key}")))
            .send()
            .await
            .unwrap();
    }
    app.client
        .get(app.url(&format!("/ping/{}", uuid::Uuid::new_v4())))
        .send()
        .await
        .unwrap();
    let body = app
        .client
        .get(app.url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        body.contains("ferroping_pings_total{kind=\"success\"} 3"),
        "{body}"
    );
    assert!(body.contains("ferroping_pings_unknown_total 1"), "{body}");
    assert!(body.contains("ferroping_checks{status=\"up\"} 1"), "{body}");
    assert!(body.contains("ferroping_outbox_pending 0"), "{body}");

    let off = TestApp::spawn(|c| c.metrics_enabled = false).await;
    assert_eq!(
        off.client
            .get(off.url("/metrics"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn healthz_ok() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app.client.get(app.url("/healthz")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn healthz_fails_while_writer_is_failing() {
    let app = TestApp::spawn(|_| {}).await;
    app.state
        .metrics
        .writer_failing
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let res = app.client.get(app.url("/healthz")).send().await.unwrap();
    assert_eq!(res.status(), 503);
    assert!(res.text().await.unwrap().contains("writer"));
}

/// Times are stored with millisecond precision. The API must show the same
/// value before and after a restart, so the running process may not keep
/// finer precision in memory than the database can hold.
#[tokio::test]
async fn timestamps_are_the_same_after_a_restart() {
    let a = TestApp::spawn(|_| {}).await;
    let id = a.create_check(60, 60).await;
    let key = a.ping_key(id);
    a.client
        .post(a.url(&format!("/ping/{key}/start")))
        .send()
        .await
        .unwrap();
    a.client
        .post(a.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    eventually(Duration::from_secs(3), || async {
        a.count("SELECT COUNT(*) FROM pings").await == 2
    })
    .await;

    let read = |app: &TestApp| {
        let (client, check, pings, flips) = (
            app.client.clone(),
            app.url(&format!("/api/v1/checks/{id}")),
            app.url(&format!("/api/v1/checks/{id}/pings")),
            app.url(&format!("/api/v1/checks/{id}/flips")),
        );
        async move {
            let mut out = Vec::new();
            for url in [check, pings, flips] {
                let v: serde_json::Value = client
                    .get(url)
                    .bearer_auth("test-key")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                out.push(v);
            }
            out
        }
    };
    let before = read(&a).await;
    let dir = a.shutdown().await;
    let b = TestApp::spawn_in(dir, WriterMode::Normal, |_| {}).await;
    let mut after = read(&b).await;
    // The ping URL holds the listener's port, which is new after the restart.
    after[0]["ping_url"] = before[0]["ping_url"].clone();
    assert_eq!(before, after);
}
