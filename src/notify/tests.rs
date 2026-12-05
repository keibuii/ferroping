use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::db::channels::{ChannelKind, ChannelRow};
use crate::db::{self, channels, checks};
use crate::domain::model::{Check, Flip, Status};
use crate::domain::schedule::period_secs;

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
        detail: None,
        tz: chrono_tz::UTC,
    }
}

/// wiremock listens on 127.0.0.1, so most tests must allow private targets.
const ALLOW_PRIVATE: TargetPolicy = TargetPolicy {
    allow_private: true,
};

/// A client guarded like the real one (resolver + redirect policy).
fn guarded_client(policy: TargetPolicy) -> reqwest::Client {
    crate::install_crypto_provider();
    target::client_builder(policy).build().unwrap()
}

fn client() -> reqwest::Client {
    guarded_client(ALLOW_PRIVATE)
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

#[test]
fn excerpt_keeps_the_end_of_the_body() {
    assert_eq!(excerpt("  \n "), None);
    assert_eq!(excerpt(" disk full \n").as_deref(), Some("disk full"));
    let long = format!("{}END", "é".repeat(1000));
    let e = excerpt(&long).unwrap();
    assert!(e.starts_with('…') && e.ends_with("END"));
    assert_eq!(e.chars().count(), DETAIL_CHARS + 1);
}

#[test]
fn messages_show_times_in_the_configured_zone_and_the_detail() {
    let mut n = down();
    n.tz = chrono_tz::Asia::Ho_Chi_Minh;
    n.detail = Some("<b>disk</b> full".into());
    // t0 is 12:00 UTC, the last ping an hour earlier: 18:00 in UTC+7.
    let t = n.text();
    assert!(t.contains("Last ping: 2026-12-02 18:00:00 +07."), "{t}");
    assert!(t.contains("Output:\n<b>disk</b> full"), "{t}");
    let h = n.telegram_html();
    assert!(h.contains("Last ping: 2026-12-02 18:00:00 +07"), "{h}");
    assert!(h.contains("<pre>&lt;b&gt;disk&lt;/b&gt; full</pre>"), "{h}");
    // The default stays UTC.
    assert!(down().text().contains("2026-12-02 11:00:00 UTC"));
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
        ALLOW_PRIVATE,
    )
    .unwrap();
    n.send(&client(), &down()).await.unwrap();
}

#[tokio::test]
async fn telegram_posts_send_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOKEN/sendMessage"))
        .and(body_partial_json(json!({
            "chat_id": "42",
            "parse_mode": "HTML",
            "disable_notification": false,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let cfg = json!({"bot_token": "TOKEN", "chat_id": "42", "api_base": server.uri()});
    build_notifier(ChannelKind::Telegram, &cfg, ALLOW_PRIVATE)
        .unwrap()
        .send(&client(), &down())
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert!(body.get("message_thread_id").is_none(), "{body}");
}

/// A topic of a forum group gets `message_thread_id`; a recovery is silent.
#[tokio::test]
async fn telegram_posts_to_a_topic_and_mutes_recoveries() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/botTOKEN/sendMessage"))
        .and(body_partial_json(json!({
            "chat_id": "-1001234",
            "message_thread_id": 42,
            "disable_notification": true,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let cfg = json!({
        "bot_token": "TOKEN", "chat_id": "-1001234", "message_thread_id": 42,
        "api_base": server.uri(),
    });
    let mut up = down();
    up.status = Status::Up;
    up.previous = Status::Down;
    build_notifier(ChannelKind::Telegram, &cfg, ALLOW_PRIVATE)
        .unwrap()
        .send(&client(), &up)
        .await
        .unwrap();
}

#[test]
fn telegram_rejects_a_bad_topic_and_a_redacted_token() {
    for cfg in [
        json!({"bot_token": "1:x", "chat_id": "1", "message_thread_id": 0}),
        json!({"bot_token": "1:x", "chat_id": "1", "message_thread_id": "a"}),
        json!({"bot_token": "123:***", "chat_id": "1"}),
    ] {
        assert!(
            build_notifier(ChannelKind::Telegram, &cfg, ALLOW_PRIVATE).is_err(),
            "{cfg}"
        );
    }
}

#[test]
fn telegram_html_escapes_and_links() {
    let mut n = down();
    n.check_name = "a<b>&c".into();
    let h = n.telegram_html();
    assert!(h.contains("<b>a&lt;b&gt;&amp;c</b> is DOWN"), "{h}");
    assert!(h.contains("Reason: deadline missed"), "{h}");
    assert!(
        h.contains(
            "<a href=\"https://ping.example.com/checks/00000000-0000-0000-0000-000000000000\">"
        ),
        "{h}"
    );
}

#[test]
fn redaction_hides_the_token_and_updates_keep_it() {
    let tg = ChannelKind::Telegram;
    let stored = json!({"bot_token": "123456:SECRET", "chat_id": "42"});
    let shown = redact_config(tg, &stored);
    assert_eq!(shown["bot_token"], "123456:***");
    assert_eq!(shown["chat_id"], "42");

    // Sent back as shown, or left out: the stored token stays.
    let mut back = shown.clone();
    back["message_thread_id"] = json!(7);
    assert_eq!(
        keep_secrets(tg, &stored, back)["bot_token"],
        "123456:SECRET"
    );
    let no_token = json!({"chat_id": "43"});
    assert_eq!(
        keep_secrets(tg, &stored, no_token)["bot_token"],
        "123456:SECRET"
    );
    // A new token replaces it.
    let new = json!({"bot_token": "999:NEW", "chat_id": "42"});
    assert_eq!(keep_secrets(tg, &stored, new)["bot_token"], "999:NEW");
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
        ALLOW_PRIVATE,
    )
    .unwrap();
    s.send(&client(), &down()).await.unwrap();
    let d = build_notifier(
        ChannelKind::Discord,
        &json!({"webhook_url": format!("{}/discord", server.uri())}),
        ALLOW_PRIVATE,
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
    let n = build_notifier(
        ChannelKind::Webhook,
        &json!({"url": server.uri()}),
        ALLOW_PRIVATE,
    )
    .unwrap();
    let err = n.send(&client(), &down()).await.unwrap_err();
    assert!(matches!(err, NotifyError::Status(500)), "{err:?}");
}

/// The guard checks every redirect hop: an allowed endpoint that redirects
/// to the cloud metadata address must not lead us there.
#[tokio::test]
async fn redirect_to_blocked_target_is_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", "http://169.254.169.254/latest"),
        )
        .mount(&server)
        .await;
    let n = build_notifier(
        ChannelKind::Webhook,
        &json!({"url": server.uri()}),
        ALLOW_PRIVATE,
    )
    .unwrap();
    let err = n.send(&client(), &down()).await.unwrap_err();
    assert!(matches!(err, NotifyError::Blocked(_)), "{err:?}");
}

#[tokio::test]
async fn more_than_three_redirects_fail() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", "/again"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", "/again"))
        .mount(&server)
        .await;
    let n = build_notifier(
        ChannelKind::Webhook,
        &json!({"url": server.uri()}),
        ALLOW_PRIVATE,
    )
    .unwrap();
    assert!(n.send(&client(), &down()).await.is_err());
    // The first request and three redirects; the fourth is refused.
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

/// A hostname (not an IP literal) passes `check_url`; the resolver is what
/// refuses it once it resolves to a private address.
#[tokio::test]
async fn hostname_resolving_to_private_address_is_blocked() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let url = format!("http://localhost:{}/hook", server.address().port());
    let deny = TargetPolicy::default();
    let n = build_notifier(ChannelKind::Webhook, &json!({ "url": url }), deny).unwrap();
    let err = n.send(&guarded_client(deny), &down()).await.unwrap_err();
    assert!(matches!(err, NotifyError::Blocked(_)), "{err:?}");
    assert!(err.to_string().contains("allow_private_targets"), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// A channel saved while private targets were allowed is refused at send
/// time once they are not: `build_notifier` runs before every send. A blocked
/// target is a normal failure: it spends an attempt and records why.
#[tokio::test]
async fn dispatcher_spends_an_attempt_on_a_blocked_target() {
    let (pool, _d, id) = outbox_fixture("http://127.0.0.1:9/hook".into()).await;
    let mut d = ctx(pool.clone());
    d.target_policy = TargetPolicy::default();
    assert_eq!(d.run_once(t0()).await.unwrap(), 1);
    let (state, attempts, _) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("pending", 1));
    let err: String = sqlx::query_scalar("SELECT last_error FROM outbox WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(err.contains("allow_private_targets"), "{err}");
}

#[test]
fn invalid_configs_are_rejected() {
    assert!(build_notifier(ChannelKind::Webhook, &json!({}), ALLOW_PRIVATE).is_err());
    assert!(
        build_notifier(
            ChannelKind::Webhook,
            &json!({"url": "ftp://x"}),
            ALLOW_PRIVATE
        )
        .is_err()
    );
    assert!(
        build_notifier(
            ChannelKind::Telegram,
            &json!({"bot_token": "t"}),
            ALLOW_PRIVATE
        )
        .is_err()
    );
    assert!(
        build_notifier(
            ChannelKind::Slack,
            &json!({"webhook_url": "nope"}),
            ALLOW_PRIVATE
        )
        .is_err()
    );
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
    let snap = crate::domain::state::RuntimeSnapshot::from(&c);
    crate::tasks::writer::write_batch(
        &pool,
        &[crate::tasks::writer::WriteEvent::Flip {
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

impl crate::common::clock::Clock for FixedClock {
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
        metrics: std::sync::Arc::new(crate::common::metrics::Metrics::default()),
        clock: std::sync::Arc::new(FixedClock(clock_now)),
        pauses: Default::default(),
        target_policy: ALLOW_PRIVATE,
        tz: chrono_tz::UTC,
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
/// made late rows due again at once: their attempts were spent in minutes,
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

/// A failing endpoint is retried on the schedule 10 s, 30 s, 90 s, 270 s,
/// 810 s, 2430 s, then every hour, and given up on after 30 attempts: about
/// a day, so an endpoint that is down overnight still gets the alert.
#[tokio::test]
async fn dispatcher_retries_with_backoff_then_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(30)
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    let mut now = t0();
    let schedule = [10, 30, 90, 270, 810, 2430].into_iter().chain([3600; 23]);
    for (attempt, wait) in (1..).zip(schedule) {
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
    assert_eq!((state.as_str(), attempts), ("failed", 30));
    let load = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(load(&d.metrics.notifications_retried_total), 29);
    assert_eq!(load(&d.metrics.notifications_failed_total), 1);
}

#[test]
fn backoff_is_capped_at_one_hour() {
    let secs = |n| dispatcher::backoff(n).as_secs();
    assert_eq!(secs(6), 2430);
    assert_eq!(secs(7), 3600, "10 s × 3^6 = 7290 s is cut to an hour");
    assert_eq!(secs(29), 3600);
    assert_eq!(secs(1000), 3600, "no overflow on a huge count");
    assert_eq!(dispatcher::MAX_ATTEMPTS, 30);
}

/// A channel and a webhook URL for the pacing and ordering tests.
async fn add_channel(pool: &db::SqlitePool, url: &str) -> Uuid {
    let ch = ChannelRow {
        id: Uuid::new_v4(),
        name: "hook".into(),
        kind: ChannelKind::Webhook,
        config: json!({ "url": url }),
        created_at: t0(),
    };
    channels::insert(pool, &ch).await.unwrap();
    ch.id
}

/// A new check linked to `channel_ids`, with one Up → Down flip written
/// through the writer (so one outbox row per channel). Returns the check.
async fn add_check_with_down(pool: &db::SqlitePool, channel_ids: Vec<Uuid>) -> Check {
    let mut c = Check::new(
        Uuid::new_v4(),
        Uuid::new_v4(),
        "backup-db",
        period_secs(60),
        Duration::seconds(0),
        t0(),
    );
    c.channel_ids = channel_ids;
    checks::insert(pool, &c).await.unwrap();
    write_flip(pool, &c, Status::Up, Status::Down).await;
    c
}

async fn write_flip(pool: &db::SqlitePool, c: &Check, from: Status, to: Status) {
    crate::tasks::writer::write_batch(
        pool,
        &[crate::tasks::writer::WriteEvent::Flip {
            flip: Flip {
                check_id: c.id,
                from,
                to,
                at: t0(),
                reason: "test".into(),
            },
            snapshot: crate::domain::state::RuntimeSnapshot::from(c),
        }],
    )
    .await
    .unwrap();
}

/// A 429 is the endpoint asking us to slow down, not a broken endpoint: the
/// row waits as long as `Retry-After` says and keeps all its attempts.
#[tokio::test]
async fn rate_limited_send_waits_and_keeps_attempts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
        .expect(1)
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    assert_eq!(d.run_once(t0()).await.unwrap(), 1);
    let (state, attempts, next) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert_eq!(next, db::ts(t0() + Duration::seconds(120)));
}

/// A row that keeps getting 429 never spends an attempt, so without another
/// limit it would stay pending forever and hold back every newer alert for
/// its (check, channel). Once it is older than the whole retry budget (the
/// sum of the backoff schedule, about a day), the next failed try gives it up.
#[tokio::test]
async fn rate_limited_row_gives_up_after_the_budget() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .expect(2)
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    let budget = Duration::from_std(dispatcher::retry_budget()).unwrap();
    assert_eq!(budget, Duration::seconds(90_040), "≈ 25 h");

    // Just inside the budget: rate limited again, still pending.
    let late = t0() + budget - Duration::seconds(1);
    assert_eq!(d.run_once(late).await.unwrap(), 1);
    let (state, attempts, next) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert_eq!(next, db::ts(late + Duration::hours(1)));

    // Past the budget: one more try, then it is given up.
    assert_eq!(d.run_once(late + Duration::hours(1)).await.unwrap(), 1);
    let (state, attempts, _) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("failed", 0));
    let err: String = sqlx::query_scalar("SELECT last_error FROM outbox WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        err.starts_with("gave up after retrying for 26 h: "),
        "{err}"
    );
    assert_eq!(
        d.metrics
            .notifications_failed_total
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

/// RF-5: `Retry-After` may be an HTTP date instead of seconds; anything else
/// falls back to the normal first backoff (10 s).
#[tokio::test]
async fn retry_after_http_date_and_garbage() {
    // The date is compared with the real time when the answer arrives, so
    // build it from the real time. HTTP dates have whole seconds, so the
    // wait comes out as 300 s, or 299 s if a second boundary passes between
    // building the header and reading it.
    let date =
        httpdate::fmt_http_date(std::time::SystemTime::now() + std::time::Duration::from_secs(300));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", date.as_str()))
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    ctx(pool.clone()).run_once(t0()).await.unwrap();
    let (state, attempts, next) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert!(
        next == db::ts(t0() + Duration::seconds(300))
            || next == db::ts(t0() + Duration::seconds(299)),
        "{next}"
    );

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "soon"))
        .mount(&server)
        .await;
    let (pool, _d, id) = outbox_fixture(server.uri()).await;
    ctx(pool.clone()).run_once(t0()).await.unwrap();
    let (state, attempts, next) = row(&pool, id).await;
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert_eq!(next, db::ts(t0() + Duration::seconds(10)));
}

/// Telegram puts the wait in the JSON body (`parameters.retry_after`).
#[tokio::test]
async fn telegram_retry_after_is_read_from_the_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "ok": false, "error_code": 429,
            "description": "Too Many Requests: retry after 7",
            "parameters": { "retry_after": 7 }
        })))
        .mount(&server)
        .await;
    let cfg = json!({"bot_token": "TOKEN", "chat_id": "42", "api_base": server.uri()});
    let err = build_notifier(ChannelKind::Telegram, &cfg, ALLOW_PRIVATE)
        .unwrap()
        .send(&client(), &down())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            NotifyError::RateLimited { retry_after: Some(d) } if d == std::time::Duration::from_secs(7)
        ),
        "{err:?}"
    );
}

/// A 429 body is read only up to its cap, even when the endpoint sends more.
#[tokio::test]
async fn read_capped_stops_at_the_cap() {
    let big = vec![b'x'; 3 * RATE_LIMIT_BODY_CAP];
    let res = reqwest::Response::from(axum::http::Response::new(big));
    assert_eq!(
        read_capped(res, RATE_LIMIT_BODY_CAP).await.len(),
        RATE_LIMIT_BODY_CAP
    );
    let small = reqwest::Response::from(axum::http::Response::new(b"{}".to_vec()));
    assert_eq!(read_capped(small, RATE_LIMIT_BODY_CAP).await, b"{}");
}

/// A huge 429 body (no `Retry-After`) is cut at the cap: it fails to parse
/// and the default wait is used, instead of buffering it all.
#[tokio::test]
async fn huge_rate_limit_body_falls_back_to_default_wait() {
    let server = MockServer::start().await;
    let mut body = br#"{"parameters":{"retry_after":7},"pad":""#.to_vec();
    body.extend(vec![b'x'; 2 * RATE_LIMIT_BODY_CAP]);
    body.extend(br#""}"#);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).set_body_bytes(body))
        .mount(&server)
        .await;
    let cfg = json!({"bot_token": "TOKEN", "chat_id": "42", "api_base": server.uri()});
    let err = build_notifier(ChannelKind::Telegram, &cfg, ALLOW_PRIVATE)
        .unwrap()
        .send(&client(), &down())
        .await
        .unwrap_err();
    assert!(
        matches!(err, NotifyError::RateLimited { retry_after: None }),
        "{err:?}"
    );
}

/// An Up must never arrive before the Down it ends. While the Down row for a
/// (check, channel) is still pending, even while it waits for its backoff,
/// the newer Up row for the same pair is held back.
#[tokio::test]
async fn down_is_delivered_before_up() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (pool, _d, down_id) = outbox_fixture(server.uri()).await;
    let d = ctx(pool.clone());
    // The Down's first send fails; it retries at t0 + 10 s.
    assert_eq!(d.run_once(t0()).await.unwrap(), 1);
    assert_eq!(row(&pool, down_id).await.1, 1);

    let check_id: String = sqlx::query_scalar("SELECT id FROM checks")
        .fetch_one(&pool)
        .await
        .unwrap();
    let c = checks::get(&pool, check_id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    write_flip(&pool, &c, Status::Down, Status::Up).await;
    let up_id: i64 = sqlx::query_scalar("SELECT MAX(id) FROM outbox")
        .fetch_one(&pool)
        .await
        .unwrap();

    // The Up is due, but the Down ahead of it is not yet: nothing is sent.
    assert_eq!(d.run_once(t0() + Duration::seconds(5)).await.unwrap(), 0);
    assert_eq!(row(&pool, up_id).await.0, "pending");
    // When the Down is due, it goes alone; the Up follows on the next pass.
    assert_eq!(d.run_once(t0() + Duration::seconds(10)).await.unwrap(), 1);
    assert_eq!(row(&pool, down_id).await.0, "sent");
    assert_eq!(row(&pool, up_id).await.0, "pending");
    assert_eq!(d.run_once(t0() + Duration::seconds(10)).await.unwrap(), 1);
    assert_eq!(row(&pool, up_id).await.0, "sent");

    let statuses: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            body["status"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(statuses, ["down", "down", "up"]);
}

/// Rows for one channel go one at a time (bursts to one endpoint are what
/// trigger its rate limit), while different channels still run in parallel,
/// so one slow endpoint does not hold up the others.
#[tokio::test]
async fn same_channel_is_sent_one_at_a_time() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(1)))
        .mount(&server)
        .await;
    let sent = |pool: db::SqlitePool| async move {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM outbox WHERE state = 'sent'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };

    // Six checks, one channel: six rows, one after another.
    let (pool, _d) = db::tests::test_pool().await;
    let ch = add_channel(&pool, &server.uri()).await;
    for _ in 0..6 {
        add_check_with_down(&pool, vec![ch]).await;
    }
    let started = std::time::Instant::now();
    assert_eq!(ctx(pool.clone()).run_once(t0()).await.unwrap(), 6);
    let took = started.elapsed();
    assert!(took >= std::time::Duration::from_secs(6), "took {took:?}");
    assert_eq!(sent(pool).await, 6);

    // One check, six channels: six rows at once.
    let (pool, _d) = db::tests::test_pool().await;
    let mut chs = Vec::new();
    for _ in 0..6 {
        chs.push(add_channel(&pool, &server.uri()).await);
    }
    add_check_with_down(&pool, chs).await;
    let started = std::time::Instant::now();
    assert_eq!(ctx(pool.clone()).run_once(t0()).await.unwrap(), 6);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
    assert_eq!(sent(pool).await, 6);
}

/// One endpoint that hangs must not hold the pass, and with it every other
/// channel's alerts: after its first timeout, that channel's other rows wait
/// for the next pass, untouched.
#[tokio::test]
async fn slow_channel_does_not_hold_other_channels() {
    let slow = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(dispatcher::SEND_TIMEOUT + std::time::Duration::from_secs(5)),
        )
        .mount(&slow)
        .await;
    let fast = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&fast)
        .await;
    let (pool, _d) = db::tests::test_pool().await;
    let slow_ch = add_channel(&pool, &slow.uri()).await;
    for _ in 0..30 {
        add_check_with_down(&pool, vec![slow_ch]).await;
    }
    let fast_ch = add_channel(&pool, &fast.uri()).await;
    add_check_with_down(&pool, vec![fast_ch]).await;

    let started = std::time::Instant::now();
    // One timed-out row on the slow channel, one sent row on the fast one.
    assert_eq!(ctx(pool.clone()).run_once(t0()).await.unwrap(), 2);
    let took = started.elapsed();
    assert!(
        took < dispatcher::SEND_TIMEOUT + std::time::Duration::from_secs(2),
        "took {took:?}"
    );
    let count = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await,
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM outbox WHERE attempts = 1 AND state = 'pending'").await,
        1
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM outbox WHERE attempts = 0 AND state = 'pending'").await,
        29
    );
}

/// A pass takes at most 10 rows of one channel; the rest stay pending and
/// untouched for the next pass.
#[tokio::test]
async fn per_channel_batch_is_capped() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let (pool, _d) = db::tests::test_pool().await;
    let ch = add_channel(&pool, &server.uri()).await;
    for _ in 0..15 {
        add_check_with_down(&pool, vec![ch]).await;
    }
    let d = ctx(pool.clone());
    assert_eq!(d.run_once(t0()).await.unwrap(), 10);
    let untouched: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM outbox WHERE state = 'pending' AND attempts = 0 AND last_error IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(untouched, 5);
    assert_eq!(d.run_once(t0()).await.unwrap(), 5);
    assert_eq!(server.received_requests().await.unwrap().len(), 15);
}

/// The per-channel cap is applied per channel in `due()`, not to the whole
/// window: a dead channel with more due rows than the whole window (100) must
/// not fill it, or every healthy channel's alerts would wait behind it.
#[tokio::test]
async fn dead_channel_does_not_starve_others() {
    let dead = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&dead)
        .await;
    let ok = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&ok)
        .await;
    let (pool, _d) = db::tests::test_pool().await;
    let dead_ch = add_channel(&pool, &dead.uri()).await;
    for _ in 0..150 {
        add_check_with_down(&pool, vec![dead_ch]).await;
    }
    // Created last: the oldest rows in the window all belong to `dead`.
    let ok_ch = add_channel(&pool, &ok.uri()).await;
    add_check_with_down(&pool, vec![ok_ch]).await;

    // Ten rows of the dead channel and the healthy channel's one row.
    assert_eq!(ctx(pool.clone()).run_once(t0()).await.unwrap(), 11);
    let sent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE state = 'sent'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sent, 1);
}

/// A channel that rate-limits us is left alone until its `Retry-After` has
/// passed. Its skipped rows are still due, so without a per-channel pause the
/// next pass (started at once) would send it another request, and so on
/// through its whole backlog.
#[tokio::test]
async fn stalled_channel_is_not_retried_in_a_tight_loop() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
        .mount(&server)
        .await;
    let (pool, _d) = db::tests::test_pool().await;
    let ch = add_channel(&pool, &server.uri()).await;
    for _ in 0..20 {
        add_check_with_down(&pool, vec![ch]).await;
    }
    let d = ctx(pool.clone());
    for _ in 0..3 {
        d.run_once(t0()).await.unwrap();
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // The dispatcher's next wake-up is the end of the pause, not "now".
    assert_eq!(
        d.next_wake(t0()).await.unwrap(),
        Some(t0() + Duration::seconds(60))
    );
    // Once the pause is over, the channel is tried again.
    d.run_once(t0() + Duration::seconds(60)).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}
