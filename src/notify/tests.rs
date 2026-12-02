use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::db::channels::{ChannelKind, ChannelRow};
use crate::db::{self, channels, checks};
use crate::model::{Check, Flip, Status};
use crate::schedule::period_secs;

fn t0() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap()
}

fn down() -> Notification {
    Notification {
        check_id: Uuid::nil(),
        check_name: "backup-db".into(),
        status: Status::Down,
        previous: Status::Up,
        at: t0(),
        last_ping_at: Some(t0() - Duration::hours(1)),
        reason: "deadline missed".into(),
        url: Some("https://ping.example.com/checks/00000000-0000-0000-0000-000000000000".into()),
        is_test: false,
    }
}

fn client() -> reqwest::Client {
    crate::install_crypto_provider();
    reqwest::Client::new()
}

#[test]
fn text_mentions_name_status_reason_and_link() {
    let t = down().text();
    assert!(t.contains("backup-db"));
    assert!(t.contains("DOWN"));
    assert!(t.contains("deadline missed"));
    assert!(t.contains("https://ping.example.com/checks/"));
    let mut up = down();
    up.status = Status::Up;
    up.previous = Status::Down;
    assert!(up.text().contains("UP"));
}

#[tokio::test]
async fn webhook_posts_expected_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(body_partial_json(json!({
            "version": 1,
            "event": "flip", "check_name": "backup-db", "status": "down",
            "previous_status": "up", "reason": "deadline missed"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let n = build_notifier(
        ChannelKind::Webhook,
        &json!({"url": format!("{}/hook", server.uri())}),
    )
    .unwrap();
    n.send(&client(), &down()).await.unwrap();
}

#[tokio::test]
async fn telegram_posts_send_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOKEN/sendMessage"))
        .and(body_partial_json(json!({"chat_id": "42"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let cfg = json!({"bot_token": "TOKEN", "chat_id": "42", "api_base": server.uri()});
    build_notifier(ChannelKind::Telegram, &cfg)
        .unwrap()
        .send(&client(), &down())
        .await
        .unwrap();
}

#[tokio::test]
async fn slack_and_discord_post_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .and(body_partial_json(json!({})))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/discord"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let s = build_notifier(
        ChannelKind::Slack,
        &json!({"webhook_url": format!("{}/slack", server.uri())}),
    )
    .unwrap();
    s.send(&client(), &down()).await.unwrap();
    let d = build_notifier(
        ChannelKind::Discord,
        &json!({"webhook_url": format!("{}/discord", server.uri())}),
    )
    .unwrap();
    d.send(&client(), &down()).await.unwrap();
    let reqs = server.received_requests().await.unwrap();
    let slack: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert!(slack["text"].as_str().unwrap().contains("backup-db"));
    let discord: serde_json::Value = serde_json::from_slice(&reqs[1].body).unwrap();
    assert!(discord["content"].as_str().unwrap().contains("backup-db"));
}

#[tokio::test]
async fn non_2xx_is_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let n = build_notifier(ChannelKind::Webhook, &json!({"url": server.uri()})).unwrap();
    let err = n.send(&client(), &down()).await.unwrap_err();
    assert!(matches!(err, NotifyError::Status(500, _)), "{err:?}");
}

#[test]
fn invalid_configs_are_rejected() {
    assert!(build_notifier(ChannelKind::Webhook, &json!({})).is_err());
    assert!(build_notifier(ChannelKind::Webhook, &json!({"url": "ftp://x"})).is_err());
    assert!(build_notifier(ChannelKind::Telegram, &json!({"bot_token": "t"})).is_err());
    assert!(build_notifier(ChannelKind::Slack, &json!({"webhook_url": "nope"})).is_err());
}

#[test]
fn backoff_grows_by_three() {
    assert_eq!(dispatcher::backoff(1), std::time::Duration::from_secs(10));
    assert_eq!(dispatcher::backoff(2), std::time::Duration::from_secs(30));
    assert_eq!(dispatcher::backoff(4), std::time::Duration::from_secs(270));
}

async fn outbox_fixture(url: String) -> (db::SqlitePool, tempfile::TempDir, i64) {
    let (pool, dir) = db::tests::test_pool().await;
    let ch = ChannelRow {
        id: Uuid::new_v4(),
        name: "hook".into(),
        kind: ChannelKind::Webhook,
        config: json!({ "url": url }),
        created_at: t0(),
    };
    channels::insert(&pool, &ch).await.unwrap();
    let mut c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "backup-db",
        period_secs(60),
        Duration::seconds(0),
        t0(),
    );
    c.channel_ids = vec![ch.id];
    checks::insert(&pool, &c).await.unwrap();
    let flip = Flip {
        check_id: c.id,
        from: Status::Up,
        to: Status::Down,
        at: t0(),
        reason: "deadline missed".into(),
    };
    let snap = crate::state::RuntimeSnapshot::from(&c);
    crate::writer::write_batch(
        &pool,
        &[crate::writer::WriteEvent::Flip {
            flip,
            snapshot: snap,
        }],
    )
    .await
    .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT id FROM outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    (pool, dir, id)
}

/// A clock that always reads the same time.
struct FixedClock(DateTime<Utc>);

impl crate::clock::Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

/// A dispatcher whose clock reads `clock_now` once a send has finished.
fn ctx_at(pool: db::SqlitePool, clock_now: DateTime<Utc>) -> dispatcher::Dispatcher {
    dispatcher::Dispatcher {
        pool,
        http: client(),
        base_url: "https://ping.example.com".into(),
        metrics: std::sync::Arc::new(crate::metrics::Metrics::default()),
        clock: std::sync::Arc::new(FixedClock(clock_now)),
    }
}

/// A dispatcher whose sends take no time: results are stamped with the `now`
/// passed to `run_once`.
fn ctx(pool: db::SqlitePool) -> dispatcher::Dispatcher {
    ctx_at(pool, DateTime::<Utc>::MIN_UTC)
}

async fn row(pool: &db::SqlitePool, id: i64) -> (String, i64, String) {
    sqlx::query_as("SELECT state, attempts, next_attempt_at FROM outbox WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn dispatcher_sends_pending_and_marks_sent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    assert_eq!(d.run_once(t0()).await.unwrap(), 1);
    assert_eq!(row(&pool, id).await.0, "sent");
    assert_eq!(d.run_once(t0()).await.unwrap(), 0);
    let body: serde_json::Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(body["status"], "down");
    assert_eq!(body["check_name"], "backup-db");
    assert!(
        body["url"]
            .as_str()
            .unwrap()
            .starts_with("https://ping.example.com/checks/")
    );
}

/// One row that cannot be decoded must not stop the others: the dispatcher
/// fails that row for good and still sends the rest. The corruption is a
/// channel `config` that is not JSON, which makes `outbox::due`'s row mapping
/// fail (a valid-JSON-but-wrong-shape config would only fail later, in
/// `build_notifier`, which is a different path).
#[tokio::test]
async fn bad_row_is_failed_and_others_are_sent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _d, good) = outbox_fixture(server.uri()).await;
    // A second channel and outbox row for the same flip, then corrupt it.
    let bad_channel = ChannelRow {
        id: Uuid::new_v4(),
        name: "broken".into(),
        kind: ChannelKind::Webhook,
        config: json!({ "url": server.uri() }),
        created_at: t0(),
    };
    channels::insert(&pool, &bad_channel).await.unwrap();
    let bad = sqlx::query(
        "INSERT INTO outbox (flip_id, channel_id, next_attempt_at, updated_at)
         SELECT flip_id, ?, next_attempt_at, updated_at FROM outbox WHERE id = ?",
    )
    .bind(bad_channel.id.to_string())
    .bind(good)
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query("UPDATE channels SET config = 'not json' WHERE id = ?")
        .bind(bad_channel.id.to_string())
        .execute(&pool)
        .await
        .unwrap();

    let d = ctx(pool.clone());
    assert_eq!(d.run_once(t0()).await.unwrap(), 2);
    assert_eq!(row(&pool, good).await.0, "sent");
    let (state, attempts, _) = row(&pool, bad).await;
    assert_eq!(
        (state.as_str(), attempts),
        ("failed", dispatcher::MAX_ATTEMPTS)
    );
    let err: String = sqlx::query_scalar("SELECT last_error FROM outbox WHERE id = ?")
        .bind(bad)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(err.starts_with("unreadable row"), "{err}");
    assert_eq!(
        d.metrics
            .notifications_failed_total
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

/// The backoff counts from when a send *finished*. A batch can take a while
/// (16 sends at a time, each up to 10 s), and counting from the batch start
/// made late rows due again at once: their 5 attempts were spent in minutes,
/// and the alert was given up on far too early.
#[tokio::test]
async fn retry_backoff_starts_when_the_send_finished() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let finished = t0() + Duration::seconds(60); // the batch took a minute
    ctx_at(pool.clone(), finished).run_once(t0()).await.unwrap();
    let (_, attempts, next) = row(&pool, id).await;
    assert_eq!(attempts, 1);
    assert_eq!(next, db::ts(finished + Duration::seconds(10)));
}

#[tokio::test]
async fn dispatcher_retries_with_backoff_then_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(5)
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    let mut now = t0();
    for (attempt, wait) in [(1, 10), (2, 30), (3, 90), (4, 270)] {
        d.run_once(now).await.unwrap();
        let (state, attempts, next) = row(&pool, id).await;
        assert_eq!((state.as_str(), attempts), ("pending", attempt));
        assert_eq!(next, db::ts(now + Duration::seconds(wait)));
        assert_eq!(
            d.run_once(now + Duration::seconds(wait - 1)).await.unwrap(),
            0,
            "not due yet"
        );
        now += Duration::seconds(wait);
    }
    d.run_once(now).await.unwrap();
    let (state, attempts, _) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("failed", 5));
}

/// One slow endpoint must not hold up every other alert: due rows are sent
/// concurrently. Six alerts to a webhook that takes 1 s each would take ≥ 6 s
/// one after another.
#[tokio::test]
async fn dispatcher_sends_due_rows_concurrently() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(1)))
        .mount(&server)
        .await;
    let (pool, dir, _id) = outbox_fixture(server.uri()).await;
    let check_id: String = sqlx::query_scalar("SELECT id FROM checks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let c = checks::get(&pool, check_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    // Five more flips, alternating, each with one outbox row.
    let events: Vec<_> = (0..5)
        .map(|i| {
            let (from, to) = if i % 2 == 0 {
                (Status::Down, Status::Up)
            } else {
                (Status::Up, Status::Down)
            };
            crate::writer::WriteEvent::Flip {
                flip: Flip {
                    check_id: c.id,
                    from,
                    to,
                    at: t0(),
                    reason: "test".into(),
                },
                snapshot: crate::state::RuntimeSnapshot::from(&c),
            }
        })
        .collect();
    crate::writer::write_batch(&pool, &events).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 6);

    let started = std::time::Instant::now();
    assert_eq!(ctx(pool.clone()).run_once(t0()).await.unwrap(), 6);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
    let sent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE state = 'sent'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sent, 6);
    drop(dir);
}
