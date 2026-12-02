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

// --- liveness, readiness and the `healthcheck` probe ---

fn set_writer_failing(app: &TestApp) {
    app.state
        .metrics
        .writer_failing
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

#[tokio::test]
async fn livez_ok_while_writer_failing() {
    let app = TestApp::spawn(|_| {}).await;
    set_writer_failing(&app);
    let res = app.client.get(app.url("/livez")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "ok");
    app.shutdown().await;
}

#[tokio::test]
async fn readyz_503_while_writer_failing() {
    let app = TestApp::spawn(|_| {}).await;
    assert_eq!(
        app.client
            .get(app.url("/readyz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    set_writer_failing(&app);
    for path in ["/readyz", "/healthz"] {
        let res = app.client.get(app.url(path)).send().await.unwrap();
        assert_eq!(res.status(), 503, "{path}");
        // The body names the problem but nothing sensitive (no paths, no SQL errors).
        assert!(res.text().await.unwrap().contains("writer"), "{path}");
    }
    app.shutdown().await;
}

#[tokio::test]
async fn readyz_stays_ok_with_unreadable_checks() {
    let app = TestApp::spawn(|_| {}).await;
    app.state
        .metrics
        .checks_unreadable
        .store(2, std::sync::atomic::Ordering::Relaxed);
    for path in ["/readyz", "/healthz"] {
        let res = app.client.get(app.url(path)).send().await.unwrap();
        assert_eq!(res.status(), 200, "{path}");
    }
    let metrics = app
        .client
        .get(app.url("/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metrics.contains("ferroping_checks_unreadable 2"),
        "{metrics}"
    );
    app.shutdown().await;
}

#[tokio::test]
async fn probe_succeeds_against_running_app() {
    let app = TestApp::spawn(|_| {}).await;
    ferroping::ops_client::probe(&app.url("/livez"))
        .await
        .unwrap();
    // A 503 from /readyz is a failed probe.
    set_writer_failing(&app);
    let err = ferroping::ops_client::probe(&app.url("/readyz"))
        .await
        .unwrap_err();
    assert!(err.contains("503"), "{err}");
    app.shutdown().await;
}

#[tokio::test]
async fn probe_fails_on_connection_refused() {
    // Bind then drop, so the port is known to be closed.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let err = ferroping::ops_client::probe(&format!("http://127.0.0.1:{port}/livez"))
        .await
        .unwrap_err();
    assert!(err.contains("connect"), "{err}");
}

#[tokio::test]
async fn probe_rejects_https_urls() {
    let err = ferroping::ops_client::probe("https://127.0.0.1:8000/livez")
        .await
        .unwrap_err();
    assert!(err.contains("https"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn probe_unix_socket_serves_livez() {
    let app = TestApp::spawn(|_| {}).await;
    let sock = app.dir.path().join("p.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let router = ferroping::http::router(app.state.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let result = ferroping::ops_client::probe_unix(&sock, "/livez").await;
    // The router holds a clone of the state (and so of the writer's sender); stop it
    // first or `shutdown` waits for the writer until its timeout.
    server.abort();
    result.unwrap();
    app.shutdown().await;
}

#[tokio::test]
async fn probe_fails_on_404() {
    let app = TestApp::spawn(|_| {}).await;
    let err = ferroping::ops_client::probe(&app.url("/nope"))
        .await
        .unwrap_err();
    assert!(err.contains("404"), "{err}");
    app.shutdown().await;
}

/// A server that accepts but never answers must fail within the 3 s budget.
#[tokio::test]
async fn probe_times_out_on_silent_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s); // keep the socket open, say nothing
        }
    });
    let started = std::time::Instant::now();
    let err = ferroping::ops_client::probe(&format!("http://127.0.0.1:{port}/livez"))
        .await
        .unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

/// IPv6 literals (`listen = "[::]:8000"` probes `http://[::1]:8000`) must connect.
#[tokio::test]
async fn probe_works_over_ipv6_loopback() {
    let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
        eprintln!("skipped: this host has no IPv6 loopback");
        return;
    };
    let port = listener.local_addr().unwrap().port();
    let app = TestApp::spawn(|_| {}).await;
    let router = ferroping::http::router(app.state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let result = ferroping::ops_client::probe(&format!("http://[::1]:{port}/livez")).await;
    server.abort();
    result.unwrap();
    app.shutdown().await;
}
