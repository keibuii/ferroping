mod common;

use std::time::Duration;

use chrono::Utc;
use common::{TestApp, eventually};
use ferroping::db::channels::{self, ChannelKind, ChannelRow};
use serde_json::json;
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn end_to_end_fail_ping_triggers_webhook() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;

    let ch = ChannelRow {
        id: Uuid::new_v4(),
        name: "hook".into(),
        kind: ChannelKind::Webhook,
        config: json!({ "url": format!("{}/hook", server.uri()) }),
        created_at: Utc::now(),
    };
    channels::insert(&app.state.pool, &ch).await.unwrap();
    let id = app.create_check(60, 10).await;
    let mut check = app.state.registry.get(&id).unwrap();
    check.channel_ids = vec![ch.id];
    ferroping::db::checks::update_config(&app.state.pool, &check)
        .await
        .unwrap();

    let res = app
        .client
        .get(app.url(&format!("/ping/{}/fail", app.ping_key(id))))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);

    eventually(Duration::from_secs(2), || async {
        !server.received_requests().await.unwrap().is_empty()
    })
    .await;
    let body: serde_json::Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(body["status"], "down");
    assert_eq!(body["reason"], "ping: fail");
    assert_eq!(body["url"], format!("{}/checks/{id}", app.base));
}

/// The ping key is the only secret: alerts go to third parties, so they carry
/// the public id and the dashboard link, never the ping URL.
#[tokio::test]
async fn notification_never_contains_the_ping_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let ch = ChannelRow {
        id: Uuid::new_v4(),
        name: "hook".into(),
        kind: ChannelKind::Webhook,
        config: json!({ "url": format!("{}/hook", server.uri()) }),
        created_at: Utc::now(),
    };
    channels::insert(&app.state.pool, &ch).await.unwrap();

    let res = app
        .client
        .post(app.url("/api/v1/checks"))
        .bearer_auth("test-key")
        .json(&json!({"name": "secret-test", "channels": [ch.id]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let v: serde_json::Value = res.json().await.unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    let key = v["ping_key"].as_str().expect("ping_key").to_string();

    let res = app
        .client
        .get(app.url(&format!("/ping/{key}/fail")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);

    eventually(Duration::from_secs(2), || async {
        !server.received_requests().await.unwrap().is_empty()
    })
    .await;
    let raw = server.received_requests().await.unwrap()[0].body.clone();
    let text = String::from_utf8(raw).unwrap();
    assert!(!text.contains(&key), "ping key leaked: {text}");
    assert!(!text.contains(&Uuid::parse_str(&key).unwrap().simple().to_string()));
    assert!(!text.contains("/ping/"), "ping URL leaked: {text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["check_id"], id);
    assert!(
        body["url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("/checks/{id}")),
        "{body}"
    );
}
