mod common;

use std::time::Duration;

use common::{TestApp, eventually};
use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "test-key";

async fn api(app: &TestApp, m: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut req = app
        .client
        .request(m, app.url(&format!("/api/v1{path}")))
        .bearer_auth(KEY);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

async fn create(app: &TestApp, body: Value) -> Value {
    let (s, v) = api(app, reqwest::Method::POST, "/checks", Some(body)).await;
    assert_eq!(s, 201, "{v}");
    v
}

#[tokio::test]
async fn api_requires_key() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app
        .client
        .get(app.url("/api/v1/checks"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["code"], "unauthorized");

    let res = app
        .client
        .get(app.url("/api/v1/checks"))
        .header("X-Api-Key", KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);

    let wrong = app
        .client
        .get(app.url("/api/v1/checks"))
        .bearer_auth("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);

    let disabled = TestApp::spawn(|c| c.api_key = None).await;
    let res = disabled
        .client
        .get(disabled.url("/api/v1/checks"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["code"], "api_disabled");
}

/// Defence in depth: even if a config with an empty key gets past validation,
/// an empty `X-Api-Key` header must not match it.
#[tokio::test]
async fn empty_api_key_never_matches_an_empty_header() {
    let app = TestApp::spawn(|c| c.api_key = Some(String::new())).await;
    let res = app
        .client
        .get(app.url("/api/v1/checks"))
        .header("X-Api-Key", "")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
}

#[tokio::test]
async fn create_with_defaults() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(&app, json!({"name": "backup"})).await;
    assert_eq!(v["name"], "backup");
    assert_eq!(
        v["schedule"],
        json!({"kind": "period", "period_secs": 86400})
    );
    assert_eq!(v["grace_secs"], 3600);
    assert_eq!(v["status"], "new");
    assert_eq!(v["n_pings"], 0);
    let id = v["id"].as_str().unwrap();
    let key = v["ping_key"].as_str().unwrap().to_string();
    assert_eq!(v["ping_url"], format!("{}/ping/{key}", app.base));
    // It is pingable right away.
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let (_, got) = api(&app, reqwest::Method::GET, &format!("/checks/{id}"), None).await;
    assert_eq!(got["status"], "up");
    assert!(got["next_deadline"].is_string());
}

#[tokio::test]
async fn create_returns_distinct_public_id_and_ping_key() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(&app, json!({"name": "backup"})).await;
    let id = v["id"].as_str().unwrap();
    let key = v["ping_key"].as_str().unwrap();
    assert_ne!(id, key);
    assert!(
        v["ping_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/ping/{key}")),
        "{v}"
    );
    // The public id is not a ping secret: pinging it finds nothing.
    let res = app
        .client
        .get(app.url(&format!("/ping/{id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
}

/// Migrating from Healthchecks: the old UUID becomes the ping key, so
/// existing ping URLs keep working. A key can belong to one check only.
#[tokio::test]
async fn create_with_existing_ping_key_keeps_it_and_duplicate_is_409() {
    let app = TestApp::spawn(|_| {}).await;
    let key = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let v = create(&app, json!({"ping_key": key, "name": "migrated"})).await;
    assert_eq!(v["ping_key"], key);
    assert_ne!(v["id"], key);
    assert_eq!(v["ping_url"], format!("{}/ping/{key}", app.base));
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/checks",
        Some(json!({"ping_key": key, "name": "again"})),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["code"], "conflict");

    // Two concurrent creates with the same new key: exactly one wins, and
    // the loser gets a clean 409, never a 500.
    let key2 = "1f8fad5b-d9cb-469f-a165-70867728950e";
    let body = json!({"ping_key": key2, "name": "race"});
    let (a, b) = tokio::join!(
        api(&app, reqwest::Method::POST, "/checks", Some(body.clone())),
        api(&app, reqwest::Method::POST, "/checks", Some(body)),
    );
    let mut codes = [a.0, b.0];
    codes.sort();
    assert_eq!(codes, [201, 409], "{a:?} {b:?}");
}

/// The ping URL and the public id must never name the same UUID, or a leaked
/// id could be mistaken for (or become) a secret key: the two sets are disjoint.
#[tokio::test]
async fn create_with_ping_key_equal_to_another_checks_id_is_409() {
    let app = TestApp::spawn(|_| {}).await;
    let other = create(&app, json!({"name": "other"})).await;
    let other_id = other["id"].as_str().unwrap();
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/checks",
        Some(json!({"ping_key": other_id, "name": "clash"})),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["code"], "conflict");
}

#[tokio::test]
async fn create_rejects_client_supplied_id() {
    let app = TestApp::spawn(|_| {}).await;
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/checks",
        Some(json!({"id": "0f8fad5b-d9cb-469f-a165-70867728950e", "name": "x"})),
    )
    .await;
    assert_eq!(s, 400, "{v}");
    assert_eq!(v["code"], "invalid_input");
}

#[tokio::test]
async fn create_cron_check_validates_tz_and_expr() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(
        &app,
        json!({"name": "report", "schedule": {"kind": "cron", "cron": "0 9 * * 1-5", "tz": "Asia/Ho_Chi_Minh"}, "grace_secs": 600}),
    )
    .await;
    assert_eq!(v["schedule"]["tz"], "Asia/Ho_Chi_Minh");
    for bad in [
        json!({"kind": "cron", "cron": "0 9 * * *", "tz": "Mars/Base"}),
        json!({"kind": "cron", "cron": "nope", "tz": "UTC"}),
    ] {
        let (s, v) = api(
            &app,
            reqwest::Method::POST,
            "/checks",
            Some(json!({"name": "x", "schedule": bad})),
        )
        .await;
        assert_eq!(s, 400, "{v}");
        assert_eq!(v["code"], "invalid_input");
    }
}

/// The error names the minimum, so an API caller knows what to send.
#[tokio::test]
async fn period_and_grace_errors_name_the_minimum() {
    let app = TestApp::spawn(|_| {}).await;
    for body in [
        json!({"name": "x", "schedule": {"kind": "period", "period_secs": 30}}),
        json!({"name": "x", "grace_secs": 30}),
    ] {
        let (s, v) = api(&app, reqwest::Method::POST, "/checks", Some(body.clone())).await;
        assert_eq!(s, 400, "{body} -> {v}");
        assert!(v["error"].as_str().unwrap().contains("60"), "{v}");
    }
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/checks",
        Some(json!({"name": "x", "schedule": {"kind": "period", "period_secs": 60}, "grace_secs": 60})),
    )
    .await;
    assert_eq!(s, 201, "{v}");
}

#[tokio::test]
async fn invalid_input_is_400() {
    let app = TestApp::spawn(|_| {}).await;
    for body in [
        json!({"name": "x", "schedule": {"kind": "period", "period_secs": 0}}),
        json!({"name": "x", "schedule": {"kind": "period", "period_secs": 59}}),
        json!({"name": "x", "grace_secs": -5}),
        json!({"name": "x", "grace_secs": 59}),
        json!({"name": ""}),
        json!({"name": "x", "channels": ["0f8fad5b-d9cb-469f-a165-70867728950e"]}),
        json!({"nam": "typo"}),
    ] {
        let (s, v) = api(&app, reqwest::Method::POST, "/checks", Some(body.clone())).await;
        assert_eq!(s, 400, "{body} -> {v}");
        assert_eq!(v["code"], "invalid_input", "{body}");
    }
    let res = app
        .client
        .post(app.url("/api/v1/checks"))
        .bearer_auth(KEY)
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
}

#[tokio::test]
async fn patch_updates_config_and_preserves_runtime() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(
        &app,
        json!({"name": "a", "schedule": {"kind": "period", "period_secs": 60}}),
    )
    .await;
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().unwrap().to_string();
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    let (s, v) = api(
        &app,
        reqwest::Method::PATCH,
        &format!("/checks/{id}"),
        Some(json!({"name": "b", "tags": ["prod", "db"], "grace_secs": 120})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["name"], "b");
    assert_eq!(v["tags"], json!(["prod", "db"]));
    assert_eq!(v["grace_secs"], 120);
    assert_eq!(v["status"], "up");
    assert_eq!(v["n_pings"], 1);
    assert_eq!(v["schedule"]["period_secs"], 60);
    let stored = ferroping::db::checks::get(&app.state.pool, id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.name, "b");
}

#[tokio::test]
async fn pause_then_ping_resumes() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(&app, json!({"name": "a"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().unwrap().to_string();
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        &format!("/checks/{id}/pause"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(v["status"], "paused");
    assert!(v["next_deadline"].is_null());
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    let (_, v) = api(&app, reqwest::Method::GET, &format!("/checks/{id}"), None).await;
    assert_eq!(v["status"], "up");
}

#[tokio::test]
async fn delete_then_ping_is_404() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(&app, json!({"name": "a"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().unwrap().to_string();
    let (s, _) = api(
        &app,
        reqwest::Method::DELETE,
        &format!("/checks/{id}"),
        None,
    )
    .await;
    assert_eq!(s, 204);
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
    let (s, v) = api(&app, reqwest::Method::GET, &format!("/checks/{id}"), None).await;
    assert_eq!(s, 404);
    assert_eq!(v["code"], "not_found");
    let (s, _) = api(
        &app,
        reqwest::Method::DELETE,
        &format!("/checks/{id}"),
        None,
    )
    .await;
    assert_eq!(s, 404);
}

/// After a merge (here the one on shutdown) a check holds only its newest
/// `pings_kept_per_check` pings, so a larger `limit` returns just those.
#[tokio::test]
async fn api_pings_limit_above_k() {
    let app = TestApp::spawn(|c| c.pings_kept_per_check = 3).await;
    let v = create(&app, json!({"name": "a"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().unwrap().to_string();
    for i in 1..=5 {
        let res = app
            .client
            .post(app.url(&format!("/ping/{key}")))
            .body(i.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
    }
    eventually(Duration::from_secs(2), || async {
        app.count("SELECT COUNT(*) FROM pings").await == 5
    })
    .await;
    let dir = app.shutdown().await;
    let app = TestApp::spawn_in(dir, ferroping::app::WriterMode::Normal, |c| {
        c.pings_kept_per_check = 3
    })
    .await;
    let (s, pings) = api(
        &app,
        reqwest::Method::GET,
        &format!("/checks/{id}/pings?limit=50"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    let bodies: Vec<&str> = pings
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["5", "4", "3"]);
}

#[tokio::test]
async fn list_and_pings_and_flips_newest_first() {
    let app = TestApp::spawn(|_| {}).await;
    let v = create(&app, json!({"name": "a"})).await;
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().unwrap().to_string();
    create(&app, json!({"name": "b"})).await;
    for suffix in ["/start", "", "/fail"] {
        app.client
            .get(app.url(&format!("/ping/{key}{suffix}")))
            .send()
            .await
            .unwrap();
    }
    let (_, list) = api(&app, reqwest::Method::GET, "/checks", None).await;
    assert_eq!(list["checks"].as_array().unwrap().len(), 2);
    assert_eq!(list["next"], Value::Null);
    eventually(Duration::from_secs(2), || async {
        api(
            &app,
            reqwest::Method::GET,
            &format!("/checks/{id}/pings"),
            None,
        )
        .await
        .1
        .as_array()
        .unwrap()
        .len()
            == 3
    })
    .await;
    let (_, pings) = api(
        &app,
        reqwest::Method::GET,
        &format!("/checks/{id}/pings?limit=2"),
        None,
    )
    .await;
    let kinds: Vec<&str> = pings
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["fail", "success"]);
    let (_, flips) = api(
        &app,
        reqwest::Method::GET,
        &format!("/checks/{id}/flips"),
        None,
    )
    .await;
    let tos: Vec<&str> = flips
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["to"].as_str().unwrap())
        .collect();
    assert_eq!(tos, ["down", "up"]);
}

#[tokio::test]
async fn channel_crud_and_invalid_config_400() {
    let app = TestApp::spawn(|_| {}).await;
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "ops", "kind": "slack", "config": {"webhook_url": "https://hooks.example.com/x"}})),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    let ch = v["id"].as_str().unwrap().to_string();
    let (s, v) = api(
        &app,
        reqwest::Method::PATCH,
        &format!("/channels/{ch}"),
        Some(json!({"name": "ops2"})),
    )
    .await;
    assert_eq!((s, v["name"].as_str()), (200, Some("ops2")));
    let (_, list) = api(&app, reqwest::Method::GET, "/channels", None).await;
    assert_eq!(list.as_array().unwrap().len(), 1);

    let check = create(&app, json!({"name": "c", "channels": [ch]})).await;
    assert_eq!(check["channels"], json!([ch]));

    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "bad", "kind": "webhook", "config": {"url": "not a url"}})),
    )
    .await;
    assert_eq!((s, v["code"].as_str()), (400, Some("invalid_input")));

    let (s, _) = api(
        &app,
        reqwest::Method::DELETE,
        &format!("/channels/{ch}"),
        None,
    )
    .await;
    assert_eq!(s, 204);
    let id = check["id"].as_str().unwrap();
    let (_, c) = api(&app, reqwest::Method::GET, &format!("/checks/{id}"), None).await;
    assert_eq!(c["channels"], json!([]));
}

/// The API never gives a Telegram bot token back, and a client can send the
/// redacted form back in an update without losing the token.
#[tokio::test]
async fn telegram_token_is_redacted_and_kept_on_update() {
    let app = TestApp::spawn(|_| {}).await;
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "tg", "kind": "telegram",
                    "config": {"bot_token": "123456:SECRET", "chat_id": "-1001"}})),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["config"]["bot_token"], "123456:***");
    let ch = v["id"].as_str().unwrap().to_string();

    let mut config = v["config"].clone();
    config["message_thread_id"] = json!(42);
    let (s, v) = api(
        &app,
        reqwest::Method::PATCH,
        &format!("/channels/{ch}"),
        Some(json!({ "config": config })),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["config"]["message_thread_id"], 42);
    let (_, list) = api(&app, reqwest::Method::GET, "/channels", None).await;
    assert!(!list.to_string().contains("SECRET"), "{list}");

    let stored = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(stored[0].config["bot_token"], "123456:SECRET");
    assert_eq!(stored[0].config["message_thread_id"], 42);
}

/// Slack, Discord and webhook secrets are hidden like the Telegram token, and
/// a rejected URL is not repeated in the error.
#[tokio::test]
async fn webhook_urls_are_redacted_and_kept_on_update() {
    let app = TestApp::spawn(|_| {}).await;
    let url = "https://hooks.slack.com/services/T0/B0/SECRET";
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "s", "kind": "slack", "config": {"webhook_url": url}})),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        v["config"]["webhook_url"],
        "https://hooks.slack.com/services/T0/B0/***"
    );
    let ch = v["id"].as_str().unwrap().to_string();
    let (s, v) = api(
        &app,
        reqwest::Method::PATCH,
        &format!("/channels/{ch}"),
        Some(json!({"name": "s2", "config": v["config"].clone()})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let stored = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap();
    assert_eq!(stored[0].config["webhook_url"], url);

    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "w", "kind": "webhook",
                    "config": {"url": "https://example.com/h?token=SECRET"}})),
    )
    .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["config"]["url"], "https://example.com/h?token=***");

    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "bad", "kind": "discord",
                    "config": {"webhook_url": "ftp://SECRET@example.com"}})),
    )
    .await;
    assert_eq!(s, 400);
    assert!(!v.to_string().contains("SECRET"), "{v}");
}

#[tokio::test]
async fn channel_test_hits_webhook() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let (_, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "hook", "kind": "webhook", "config": {"url": server.uri()}})),
    )
    .await;
    let ch = v["id"].as_str().unwrap();
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        &format!("/channels/{ch}/test"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let body: Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(body["event"], "test");
}

/// The cloud metadata address is refused even with private targets allowed.
#[tokio::test]
async fn create_channel_rejects_blocked_ip_literal() {
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "meta", "kind": "webhook", "config": {"url": "http://169.254.169.254/x"}})),
    )
    .await;
    assert_eq!((s, v["code"].as_str()), (400, Some("invalid_input")), "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("never allowed"),
        "{v}"
    );
}

#[tokio::test]
async fn private_target_blocked_by_default() {
    let server = MockServer::start().await;
    let app = TestApp::spawn(|_| {}).await;
    let url = format!("http://127.0.0.1:{}/hook", server.address().port());
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "hook", "kind": "webhook", "config": {"url": url}})),
    )
    .await;
    assert_eq!((s, v["code"].as_str()), (400, Some("invalid_input")), "{v}");
    let msg = v["error"].as_str().unwrap();
    assert!(msg.contains("allow_private_targets"), "{msg}");
    assert!(msg.contains("FERROPING_ALLOW_PRIVATE_TARGETS"), "{msg}");
}

/// The endpoint's error body may hold anything (an internal service's
/// answer, if it is one); it must never be shown back to the user.
#[tokio::test]
async fn upstream_error_body_is_not_echoed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("SECRET"))
        .mount(&server)
        .await;
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let (_, v) = api(
        &app,
        reqwest::Method::POST,
        "/channels",
        Some(json!({"name": "hook", "kind": "webhook", "config": {"url": server.uri()}})),
    )
    .await;
    let ch = v["id"].as_str().unwrap();
    let (s, v) = api(
        &app,
        reqwest::Method::POST,
        &format!("/channels/{ch}/test"),
        None,
    )
    .await;
    assert_eq!(s, 502, "{v}");
    assert!(!v.to_string().contains("SECRET"), "{v}");
    assert!(v["error"].as_str().unwrap().contains("500"), "{v}");
}

/// Pausing needs a writer slot. With the queue full (writer stuck or a disk
/// failing), the API must answer promptly with 503 and leave the check as it
/// was, not hang, and not change memory without a matching database write.
#[tokio::test]
async fn pause_with_full_writer_queue_returns_503_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let app = TestApp::spawn_in(dir, ferroping::app::WriterMode::Paused, |c| {
        c.writer_queue_capacity = 1
    })
    .await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    // The first ping makes the check Up and fills the only queue slot.
    let url = app.url(&format!("/ping/{key}"));
    assert_eq!(app.client.get(&url).send().await.unwrap().status(), 200);

    let res = tokio::time::timeout(
        Duration::from_secs(15),
        api(
            &app,
            reqwest::Method::POST,
            &format!("/checks/{id}/pause"),
            None,
        ),
    )
    .await
    .expect("pause must not hang while the writer queue is full");
    assert_eq!(res.0, 503, "{}", res.1);
    assert_eq!(res.1["code"], "busy");
    assert_eq!(
        app.state.registry.get(&id).unwrap().status,
        ferroping::domain::model::Status::Up
    );
}

/// Configuration changes run one at a time: a PATCH waits while another change
/// holds the lock, instead of interleaving its database and memory updates.
#[tokio::test]
async fn config_changes_are_serialized() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let guard = app.state.config_lock.lock().await;
    let req = app
        .client
        .patch(app.url(&format!("/api/v1/checks/{id}")))
        .bearer_auth(KEY)
        .json(&json!({"name": "renamed"}))
        .send();
    let patch = tokio::spawn(req);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !patch.is_finished(),
        "PATCH ran while another change held the lock"
    );
    drop(guard);
    let res = patch.await.unwrap().unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(app.state.registry.get(&id).unwrap().name, "renamed");
}

/// The version is part of every REST URL; an unknown version is not served.
#[tokio::test]
async fn api_is_served_only_under_its_version_prefix() {
    let app = TestApp::spawn(|_| {}).await;
    let get = |path: &'static str| app.client.get(app.url(path)).bearer_auth(KEY).send();
    assert_eq!(get("/api/v1/checks").await.unwrap().status(), 200);
    assert_eq!(get("/api/v1/channels").await.unwrap().status(), 200);
    assert_eq!(get("/api/v2/checks").await.unwrap().status(), 404);
    assert_eq!(get("/api/checks").await.unwrap().status(), 404);
}

async fn get_checks(app: &TestApp, key: &str, xff: Option<&str>) -> reqwest::Response {
    let mut req = app.client.get(app.url("/api/v1/checks")).bearer_auth(key);
    if let Some(x) = xff {
        req = req.header("X-Forwarded-For", x);
    }
    req.send().await.unwrap()
}

#[tokio::test]
async fn api_key_lockout() {
    let app = TestApp::spawn(|_| {}).await;
    for _ in 0..10 {
        assert_eq!(get_checks(&app, "wrong", None).await.status(), 401);
    }
    // Locked: even the right key is refused.
    let res = get_checks(&app, KEY, None).await;
    assert_eq!(res.status(), 429);
    assert!(res.headers().contains_key("retry-after"));
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["code"], "too_many_attempts");
}

#[tokio::test]
async fn lockout_is_per_ip_and_spares_pings() {
    let app = TestApp::spawn(|c| c.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()]).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    for _ in 0..10 {
        let r = get_checks(&app, "wrong", Some("203.0.113.7")).await;
        assert_eq!(r.status(), 401);
    }
    assert_eq!(
        get_checks(&app, KEY, Some("203.0.113.7")).await.status(),
        429
    );
    // A different client behind the same proxy is unaffected.
    assert_eq!(
        get_checks(&app, KEY, Some("203.0.113.8")).await.status(),
        200
    );
    // The locked IP can still ping: the limiter is not on that path.
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .header("X-Forwarded-For", "203.0.113.7")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
}

fn names(list: &Value) -> Vec<String> {
    list["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

/// `GET /checks` pages through every check in name order with an opaque
/// cursor; `next` is null on the last page.
#[tokio::test]
async fn page_returns_sorted_slices_with_cursor() {
    let app = TestApp::spawn(|_| {}).await;
    for i in (0..250).rev() {
        create(&app, json!({"name": format!("job-{i:03}")})).await;
    }
    let mut path = "/checks".to_string();
    let mut sizes = Vec::new();
    let mut all = Vec::new();
    loop {
        let (s, v) = api(&app, reqwest::Method::GET, &path, None).await;
        assert_eq!(s, 200, "{v}");
        sizes.push(v["checks"].as_array().unwrap().len());
        all.extend(names(&v));
        match v["next"].as_str() {
            Some(next) => path = format!("/checks?after={next}"),
            None => break,
        }
    }
    assert_eq!(sizes, [100, 100, 50]);
    let expected: Vec<String> = (0..250).map(|i| format!("job-{i:03}")).collect();
    assert_eq!(all, expected);

    // An explicit limit; the cursor is opaque but stable.
    let (_, v) = api(&app, reqwest::Method::GET, "/checks?limit=3", None).await;
    assert_eq!(names(&v), ["job-000", "job-001", "job-002"]);
    let next = v["next"].as_str().unwrap();
    let (_, v) = api(
        &app,
        reqwest::Method::GET,
        &format!("/checks?limit=3&after={next}"),
        None,
    )
    .await;
    assert_eq!(names(&v), ["job-003", "job-004", "job-005"]);
}

#[tokio::test]
async fn filter_by_status_and_tag() {
    let app = TestApp::spawn(|_| {}).await;
    let a = create(&app, json!({"name": "a", "tags": ["prod"]})).await;
    create(&app, json!({"name": "b", "tags": ["prod"]})).await;
    create(&app, json!({"name": "c", "tags": ["dev"]})).await;
    let id = a["id"].as_str().unwrap();
    let (s, _) = api(
        &app,
        reqwest::Method::POST,
        &format!("/checks/{id}/pause"),
        None,
    )
    .await;
    assert_eq!(s, 200);

    let get = |q: &'static str| api(&app, reqwest::Method::GET, q, None);
    assert_eq!(names(&get("/checks?tag=prod").await.1), ["a", "b"]);
    assert_eq!(names(&get("/checks?status=paused").await.1), ["a"]);
    assert_eq!(names(&get("/checks?status=new&tag=prod").await.1), ["b"]);
    assert!(names(&get("/checks?tag=nope").await.1).is_empty());

    for bad in [
        "/checks?after=not-a-cursor!",
        "/checks?after=AAAA",
        "/checks?status=bogus",
        "/checks?limit=-1",
    ] {
        let (s, v) = get(bad).await;
        assert_eq!(
            (s, v["code"].as_str()),
            (400, Some("invalid_input")),
            "{bad}: {v}"
        );
    }
}

/// A bad `?limit=` on the history endpoints is a v1 JSON error, like every
/// other bad input, not axum's plain-text rejection.
#[tokio::test]
async fn bad_history_limit_is_a_json_error() {
    let app = TestApp::spawn(|_| {}).await;
    let id = create(&app, json!({"name": "c"})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    for what in ["pings", "flips"] {
        let (s, v) = api(
            &app,
            reqwest::Method::GET,
            &format!("/checks/{id}/{what}?limit=abc"),
            None,
        )
        .await;
        assert_eq!(
            (s, v["code"].as_str()),
            (400, Some("invalid_input")),
            "{what}: {v}"
        );
    }
}
