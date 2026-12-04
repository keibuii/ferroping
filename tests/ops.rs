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
    ferroping::http::ops_client::probe(&app.url("/livez"))
        .await
        .unwrap();
    // A 503 from /readyz is a failed probe.
    set_writer_failing(&app);
    let err = ferroping::http::ops_client::probe(&app.url("/readyz"))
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
    let err = ferroping::http::ops_client::probe(&format!("http://127.0.0.1:{port}/livez"))
        .await
        .unwrap_err();
    assert!(err.contains("connect"), "{err}");
}

#[tokio::test]
async fn probe_rejects_https_urls() {
    let err = ferroping::http::ops_client::probe("https://127.0.0.1:8000/livez")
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
    let result = ferroping::http::ops_client::probe_unix(&sock, "/livez").await;
    // The router holds a clone of the state (and so of the writer's sender); stop it
    // first or `shutdown` waits for the writer until its timeout.
    server.abort();
    result.unwrap();
    app.shutdown().await;
}

#[tokio::test]
async fn probe_fails_on_404() {
    let app = TestApp::spawn(|_| {}).await;
    let err = ferroping::http::ops_client::probe(&app.url("/nope"))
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
    let err = ferroping::http::ops_client::probe(&format!("http://127.0.0.1:{port}/livez"))
        .await
        .unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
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
    let result = ferroping::http::ops_client::probe(&format!("http://[::1]:{port}/livez")).await;
    server.abort();
    result.unwrap();
    app.shutdown().await;
}

// --- metrics operators can alert on ---

/// The series added for alerting on ferroping itself. `ferroping_process_open_fds`
/// is Linux-only and checked separately.
const OPERATOR_SERIES: [&str; 12] = [
    "ferroping_build_info{version=\"",
    "ferroping_writer_failing ",
    "ferroping_merge_failing ",
    "ferroping_writer_last_batch_timestamp_seconds ",
    "ferroping_writer_batch_seconds_sum ",
    "ferroping_writer_batch_seconds_count ",
    "ferroping_outbox_oldest_pending_age_seconds ",
    "ferroping_db_size_bytes ",
    "ferroping_db_wal_size_bytes ",
    "ferroping_metrics_scrape_errors_total ",
    "ferroping_checks_unreadable ",
    "ferroping_flip_commit_delay_max_seconds ",
];

async fn scrape(app: &TestApp) -> String {
    let res = app.client.get(app.url("/metrics")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    res.text().await.unwrap()
}

#[tokio::test]
async fn metrics_exposition_has_operator_series() {
    let app = TestApp::spawn(|_| {}).await;
    let last_batch = |body: &str| -> i64 {
        body.lines()
            .find_map(|l| l.strip_prefix("ferroping_writer_last_batch_timestamp_seconds "))
            .unwrap()
            .parse()
            .unwrap()
    };
    let before = last_batch(&scrape(&app).await);
    let id = app.create_check(60, 60).await;
    let key = app.ping_key(id);
    app.client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    common::eventually(std::time::Duration::from_secs(5), || async {
        app.count("SELECT COUNT(*) FROM pings").await == 1
    })
    .await;
    let body = scrape(&app).await;
    for name in OPERATOR_SERIES {
        assert!(body.contains(name), "missing {name}\n{body}");
    }
    assert!(
        body.contains(&format!(
            "ferroping_build_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        )),
        "{body}"
    );
    assert!(body.contains("ferroping_writer_failing 0"), "{body}");
    assert!(body.contains("ferroping_merge_failing 0"), "{body}");
    assert!(
        body.contains("ferroping_outbox_oldest_pending_age_seconds 0"),
        "{body}"
    );
    // Never goes backwards; the batch just committed moves it to now or later.
    assert!(last_batch(&body) >= before, "{body}");
    if cfg!(target_os = "linux") {
        assert!(body.contains("ferroping_process_open_fds "), "{body}");
    }
    // A failed query must omit its line, never write a negative sentinel.
    for line in body
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let value: f64 = line.split_whitespace().last().unwrap().parse().unwrap();
        assert!(value >= 0.0, "negative sample: {line}");
    }
    app.shutdown().await;
}

/// Every `ferroping_*` name used in an `expr:` of the example alert rules must be
/// a series that `/metrics` really exposes, so a renamed metric breaks this test
/// instead of silently disarming an alert.
#[tokio::test]
async fn alert_rules_reference_only_exposed_metrics() {
    let app = TestApp::spawn(|_| {}).await;
    let body = scrape(&app).await;
    app.shutdown().await;
    let exposed: std::collections::HashSet<&str> = body
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split(['{', ' ']).next())
        .collect();
    // ferroping exposes no histograms, so there are no `_bucket` suffixes to strip.
    let rules = std::fs::read_to_string("examples/prometheus-alerts.yml").unwrap();
    let mut used = std::collections::BTreeSet::new();
    for line in rules.lines().map(str::trim) {
        let Some(expr) = line.strip_prefix("expr:") else {
            continue;
        };
        let mut rest = expr;
        while let Some(at) = rest.find("ferroping_") {
            let tail = &rest[at..];
            let end = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            used.insert(tail[..end].to_string());
            rest = &tail[end..];
        }
    }
    for name in &used {
        assert!(
            exposed.contains(name.as_str()),
            "{name} is not exposed\n{body}"
        );
    }
    for required in [
        "ferroping_writer_failing",
        "ferroping_merge_failing",
        "ferroping_outbox_oldest_pending_age_seconds",
        "ferroping_notifications_failed_total",
        "ferroping_checks_unreadable",
        "ferroping_merge_errors_total",
        "ferroping_writer_last_batch_timestamp_seconds",
    ] {
        assert!(used.contains(required), "no rule uses {required}: {used:?}");
    }
}

#[tokio::test]
async fn oldest_pending_age_counts_from_the_flip_time() {
    let app = TestApp::spawn(|_| {}).await;
    let id = app.create_check(60, 60).await;
    let pool = &app.state.pool;
    let at = ferroping::db::ts(chrono::Utc::now() - chrono::Duration::hours(1));
    // Retry far in the future, so the dispatcher leaves the row alone.
    let later = ferroping::db::ts(chrono::Utc::now() + chrono::Duration::days(1));
    sqlx::query("INSERT INTO channels (id, name, kind, config, created_at) VALUES ('c1', 'h', 'webhook', '{}', ?)")
        .bind(&at)
        .execute(pool)
        .await
        .unwrap();
    let flip = sqlx::query("INSERT INTO flips (check_id, from_status, to_status, at, reason) VALUES (?, 'up', 'down', ?, 'x')")
        .bind(id.to_string())
        .bind(&at)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
    sqlx::query("INSERT INTO outbox (flip_id, channel_id, state, next_attempt_at, updated_at) VALUES (?, 'c1', 'pending', ?, ?)")
        .bind(flip)
        .bind(&later)
        .bind(&at)
        .execute(pool)
        .await
        .unwrap();
    let body = scrape(&app).await;
    let age: f64 = body
        .lines()
        .find_map(|l| l.strip_prefix("ferroping_outbox_oldest_pending_age_seconds "))
        .unwrap()
        .parse()
        .unwrap();
    assert!((3500.0..3700.0).contains(&age), "{age}");
    app.shutdown().await;
}
