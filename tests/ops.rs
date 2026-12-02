//! Security headers on every response, the `/metrics` bearer token, and the rule that
//! templates carry no inline scripts or styles (the CSP forbids them).
//!
//! Rust concepts shown here: reading a directory with `std::fs`, iterating headers.

mod common;

use common::TestApp;

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
                   frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn assert_security_headers(path: &str, h: &reqwest::header::HeaderMap) {
    assert_eq!(h["content-security-policy"], CSP, "{path}");
    assert_eq!(h["x-content-type-options"], "nosniff", "{path}");
    assert_eq!(h["x-frame-options"], "DENY", "{path}");
    assert_eq!(h["referrer-policy"], "same-origin", "{path}");
}

#[tokio::test]
async fn responses_carry_security_headers() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    let paths = [
        "/".to_string(),
        "/login".to_string(),
        "/static/app.js".to_string(),
        "/api/v1/checks".to_string(), // 401: errors carry them too
        format!("/ping/{key}"),
        "/healthz".to_string(),
        "/metrics".to_string(),
        "/nonexistent".to_string(),
    ];
    for path in paths {
        let res = app.client.get(app.url(&path)).send().await.unwrap();
        assert_security_headers(&path, res.headers());
    }
    app.shutdown().await;
}

#[tokio::test]
async fn app_js_is_served_as_javascript() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app
        .client
        .get(app.url("/static/app.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(
        res.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    app.shutdown().await;
}

#[test]
fn templates_have_no_inline_handlers() {
    let mut seen = 0;
    for entry in std::fs::read_dir("templates").unwrap() {
        let path = entry.unwrap().path();
        let html = std::fs::read_to_string(&path).unwrap().to_lowercase();
        seen += 1;
        for banned in [
            "onclick=",
            "onsubmit=",
            "onchange=",
            "style=",
            "hx-on",
            "<style",
        ] {
            assert!(!html.contains(banned), "{path:?} contains {banned}");
        }
        // Every <script> must be an external file: `<script src=...>`.
        for part in html.split("<script").skip(1) {
            let tag_end = part.find('>').unwrap();
            assert!(
                part[..tag_end].contains("src="),
                "{path:?} has an inline script"
            );
        }
    }
    assert!(seen >= 8, "templates directory not found or empty");
}

#[tokio::test]
async fn metrics_token_required_when_set() {
    let app = TestApp::spawn(|c| c.metrics_token = Some("scrape-me".into())).await;
    let get = |auth: Option<&'static str>| {
        let mut r = app.client.get(app.url("/metrics"));
        if let Some(a) = auth {
            r = r.header("authorization", a);
        }
        async move { r.send().await.unwrap() }
    };
    assert_eq!(get(None).await.status(), 401);
    assert_eq!(get(Some("Bearer wrong")).await.status(), 401);
    assert_eq!(get(Some("scrape-me")).await.status(), 401);
    let ok = get(Some("Bearer scrape-me")).await;
    assert_eq!(ok.status(), 200);
    assert!(ok.text().await.unwrap().contains("ferroping_pings_total"));
    app.shutdown().await;
}

#[tokio::test]
async fn metrics_open_without_token() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app.client.get(app.url("/metrics")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    app.shutdown().await;
}
