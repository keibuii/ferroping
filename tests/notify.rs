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
    let app = TestApp::spawn(|_| {}).await;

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
        .get(app.url(&format!("/ping/{id}/fail")))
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
