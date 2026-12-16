mod common;

use common::TestApp;
use reqwest::header::{COOKIE, LOCATION, SET_COOKIE};
use serde_json::json;

async fn login(app: &TestApp) -> String {
    let res = app
        .client
        .post(app.url("/login"))
        .form(&[("password", "admin-pass")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let cookie = res.headers()[SET_COOKIE].to_str().unwrap();
    cookie.split(';').next().unwrap().to_string()
}

async fn get(app: &TestApp, path: &str, cookie: &str) -> (u16, String) {
    let res = app
        .client
        .get(app.url(path))
        .header(COOKIE, cookie)
        .send()
        .await
        .unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

async fn api_create(app: &TestApp, name: &str) -> String {
    let res = app
        .client
        .post(app.url("/api/v1/checks"))
        .bearer_auth("test-key")
        .json(&json!({ "name": name }))
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = res.json().await.unwrap();
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn dashboard_redirects_to_login() {
    let app = TestApp::spawn(|_| {}).await;
    for path in ["/", "/checks/new", "/channels"] {
        let res = app.client.get(app.url(path)).send().await.unwrap();
        assert_eq!(res.status(), 303, "{path}");
        assert_eq!(res.headers()[LOCATION], "/login");
    }
    let res = app.client.get(app.url("/login")).send().await.unwrap();
    assert_eq!(res.status(), 200);
}

#[tokio::test]
async fn wrong_password_rejected() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app
        .client
        .post(app.url("/login"))
        .form(&[("password", "nope")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
    assert!(res.headers().get(SET_COOKIE).is_none());
    assert!(res.text().await.unwrap().contains("Wrong password"));
}

#[tokio::test]
async fn forged_cookie_is_rejected() {
    let app = TestApp::spawn(|_| {}).await;
    let (status, _) = get(&app, "/", "ferroping_session=9999999999").await;
    assert_eq!(status, 303);
}

#[tokio::test]
async fn login_disabled_without_admin_password() {
    let app = TestApp::spawn(|c| c.admin_password = None).await;
    let body = app
        .client
        .get(app.url("/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("FERROPING_ADMIN_PASSWORD"));
    let res = app
        .client
        .post(app.url("/login"))
        .form(&[("password", "")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);
}

#[tokio::test]
async fn login_sets_secure_cookie_only_on_https() {
    let https = TestApp::spawn(|c| c.base_url = "https://ping.example.com".into()).await;
    let res = https
        .client
        .post(https.url("/login"))
        .form(&[("password", "admin-pass")])
        .send()
        .await
        .unwrap();
    let c = res.headers()[SET_COOKIE].to_str().unwrap().to_string();
    assert!(c.contains("Secure"), "{c}");
    assert!(c.contains("HttpOnly"), "{c}");
    assert!(c.contains("SameSite=Lax"), "{c}");

    let http = TestApp::spawn(|_| {}).await;
    let res = http
        .client
        .post(http.url("/login"))
        .form(&[("password", "admin-pass")])
        .send()
        .await
        .unwrap();
    let c = res.headers()[SET_COOKIE].to_str().unwrap().to_string();
    assert!(!c.contains("Secure"), "{c}");
}

#[tokio::test]
async fn logged_in_user_sees_check_list_and_detail() {
    let app = TestApp::spawn(|_| {}).await;
    let id = api_create(&app, "nightly-backup").await;
    let cookie = login(&app).await;
    let (s, body) = get(&app, "/", &cookie).await;
    assert_eq!(s, 200);
    assert!(body.contains("nightly-backup"));
    assert!(body.contains("hx-get=\"/partials/checks\""));
    let (s, table) = get(&app, "/partials/checks", &cookie).await;
    assert_eq!(s, 200);
    assert!(table.contains("nightly-backup"));
    let (s, detail) = get(&app, &format!("/checks/{id}"), &cookie).await;
    assert_eq!(s, 200);
    // The detail page shows the secret ping URL, built from the ping key.
    let key = app.ping_key(id.parse().unwrap());
    assert!(detail.contains(&format!("{}/ping/{key}", app.base)));
    assert!(!detail.contains(&format!("/ping/{id}")));
}

/// The detail page shows ping and flip times in `notify_timezone`, like the
/// alerts do, and says which zone in the column headers.
#[tokio::test]
async fn detail_page_times_use_notify_timezone() {
    let app = TestApp::spawn(|c| c.notify_timezone = "Asia/Ho_Chi_Minh".into()).await;
    let id = api_create(&app, "tz-check").await;
    let key = app.ping_key(id.parse().unwrap());
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}/fail")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    common::eventually(std::time::Duration::from_secs(2), || async {
        app.count("SELECT COUNT(*) FROM flips").await == 1
    })
    .await;
    let at: i64 = sqlx::query_scalar("SELECT received_at FROM pings")
        .fetch_one(&app.state.pool)
        .await
        .unwrap();
    let local = chrono::DateTime::from_timestamp_millis(at)
        .unwrap()
        .with_timezone(&chrono_tz::Asia::Ho_Chi_Minh)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    let cookie = login(&app).await;
    let (s, detail) = get(&app, &format!("/checks/{id}"), &cookie).await;
    assert_eq!(s, 200);
    assert_eq!(detail.matches("Time (Asia/Ho_Chi_Minh)").count(), 2);
    assert!(!detail.contains("Time (UTC)"));
    // Once in the pings table, once in the status changes.
    assert_eq!(detail.matches(&local).count(), 2, "{local} in {detail}");
}

#[tokio::test]
async fn create_check_via_form() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url("/checks"))
        .header(COOKIE, &cookie)
        .form(&[
            ("name", "from-form"),
            ("description", ""),
            ("tags", "a b"),
            ("schedule_kind", "cron"),
            ("period_secs", "86400"),
            ("cron", "*/5 * * * *"),
            ("tz", "UTC"),
            ("grace_secs", "60"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let loc = res.headers()[LOCATION].to_str().unwrap().to_string();
    let id: uuid::Uuid = loc.trim_start_matches("/checks/").parse().unwrap();
    let c = app.state.registry.get(&id).unwrap();
    assert_eq!(c.name, "from-form");
    assert_eq!(c.tags, vec!["a", "b"]);

    // Invalid input re-renders the form with the error.
    let res = app
        .client
        .post(app.url("/checks"))
        .header(COOKIE, &cookie)
        .form(&[
            ("name", "bad"),
            ("schedule_kind", "cron"),
            ("cron", "nope"),
            ("tz", "UTC"),
            ("grace_secs", "60"),
            ("period_secs", "60"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    assert!(res.text().await.unwrap().contains("invalid cron"));
}

/// The create form can keep an existing ping key (migration); the edit form
/// has no such field, and a duplicate key re-renders the form with an error.
#[tokio::test]
async fn create_form_accepts_an_existing_ping_key() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let (_, page) = get(&app, "/checks/new", &cookie).await;
    assert!(page.contains(r#"name="ping_key""#));
    let key = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let form = [
        ("name", "migrated"),
        ("schedule_kind", "period"),
        ("period_secs", "60"),
        ("grace_secs", "60"),
        ("ping_key", key),
    ];
    let res = app
        .client
        .post(app.url("/checks"))
        .header(COOKIE, &cookie)
        .form(&form)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let loc = res.headers()[LOCATION].to_str().unwrap().to_string();
    let id: uuid::Uuid = loc.trim_start_matches("/checks/").parse().unwrap();
    assert_eq!(app.ping_key(id).to_string(), key);
    let (_, edit) = get(&app, &format!("/checks/{id}/edit"), &cookie).await;
    assert!(!edit.contains(r#"name="ping_key""#));

    let res = app
        .client
        .post(app.url("/checks"))
        .header(COOKIE, &cookie)
        .form(&form)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    assert!(res.text().await.unwrap().contains("already exists"));
}

#[tokio::test]
async fn templates_escape_html() {
    let app = TestApp::spawn(|_| {}).await;
    api_create(&app, "<script>alert(1)</script>").await;
    let cookie = login(&app).await;
    let (_, body) = get(&app, "/", &cookie).await;
    assert!(!body.contains("<script>alert(1)</script>"));
    assert!(body.contains("&#60;script&#62;") || body.contains("&lt;script&gt;"));
}

#[tokio::test]
async fn pause_and_delete_via_forms() {
    let app = TestApp::spawn(|_| {}).await;
    let id = api_create(&app, "x").await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url(&format!("/checks/{id}/pause")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    assert_eq!(
        app.state.registry.get(&id.parse().unwrap()).unwrap().status,
        ferroping::domain::model::Status::Paused
    );
    let res = app
        .client
        .post(app.url(&format!("/checks/{id}/delete")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    assert!(!app.state.registry.contains(&id.parse().unwrap()));
}

#[tokio::test]
async fn channel_form_creates_channel() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url("/channels"))
        .header(COOKIE, &cookie)
        .form(&[
            ("name", "tg"),
            ("kind", "telegram"),
            ("bot_token", "123:abc"),
            ("chat_id", "42"),
            ("message_thread_id", "7"),
            ("url", ""),
            ("webhook_url", ""),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let (_, body) = get(&app, "/channels", &cookie).await;
    assert!(body.contains("tg"));
    assert!(body.contains("telegram"));
    assert!(body.contains("chat 42, topic 7"));
    assert!(!body.contains("123:abc"), "the token is never shown");
}

/// The check form repeats `channels=` once per ticked box. Both links must be
/// stored, in the DB and in the in-memory registry. The POST carries the
/// same-origin `Origin` header, as a browser would send it.
#[tokio::test]
async fn dashboard_form_saves_multiple_channels() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    for name in ["one", "two"] {
        let res = app
            .client
            .post(app.url("/channels"))
            .header(COOKIE, &cookie)
            .header("Origin", &app.base)
            .form(&[
                ("name", name),
                ("kind", "telegram"),
                ("bot_token", "123:abc"),
                ("chat_id", "42"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 303);
    }
    let ids: Vec<String> = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.id.to_string())
        .collect();
    assert_eq!(ids.len(), 2);

    let res = app
        .client
        .post(app.url("/checks"))
        .header(COOKIE, &cookie)
        .header("Origin", &app.base)
        .form(&[
            ("name", "multi"),
            ("schedule_kind", "period"),
            ("period_secs", "3600"),
            ("grace_secs", "60"),
            ("channels", ids[0].as_str()),
            ("channels", ids[1].as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let loc = res.headers()[LOCATION].to_str().unwrap().to_string();
    let id: uuid::Uuid = loc.trim_start_matches("/checks/").parse().unwrap();
    let mut linked = app.state.registry.get(&id).unwrap().channel_ids.clone();
    linked.sort();
    let mut want: Vec<uuid::Uuid> = ids.iter().map(|s| s.parse().unwrap()).collect();
    want.sort();
    assert_eq!(linked, want);
    assert_eq!(
        app.count(&format!(
            "SELECT COUNT(*) FROM check_channels WHERE check_id = '{id}'"
        ))
        .await,
        2
    );
}

#[tokio::test]
async fn static_htmx_served() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app
        .client
        .get(app.url("/static/htmx.min.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert!(
        res.headers()["content-type"]
            .to_str()
            .unwrap()
            .contains("javascript")
    );
    let res = app
        .client
        .get(app.url("/static/nope.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
}

#[tokio::test]
async fn favicon_served_as_svg_and_linked_from_pages() {
    let app = TestApp::spawn(|_| {}).await;
    let res = app
        .client
        .get(app.url("/static/favicon.svg"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/svg+xml");
    assert!(res.text().await.unwrap().starts_with("<svg"));

    // The login page is the one page everybody sees, signed in or not.
    let html = app
        .client
        .get(app.url("/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains(r#"<link rel="icon" href="/static/favicon.svg" type="image/svg+xml">"#));
    assert!(html.contains(r#"class="brand-mark""#));
    assert!(html.contains(r#"<link rel="icon" href="/favicon.ico" sizes="32x32">"#));
    assert!(html.contains(r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png">"#));
}

/// Browsers and iOS ask for these at the site root even when a page links
/// nothing, so they are served there, without a session.
#[tokio::test]
async fn root_icons_served_with_their_formats() {
    let app = TestApp::spawn(|_| {}).await;
    // (path, content type, the file's first bytes: its format's "magic number")
    let cases: [(&str, &str, &[u8]); 2] = [
        ("/favicon.ico", "image/x-icon", &[0, 0, 1, 0]),
        ("/apple-touch-icon.png", "image/png", b"\x89PNG"),
    ];
    for (path, mime, magic) in cases {
        let res = app.client.get(app.url(path)).send().await.unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.headers()["content-type"], mime, "{path}");
        let body = res.bytes().await.unwrap();
        assert!(body.starts_with(magic), "{path} is not a {mime}");
    }
}

#[tokio::test]
async fn login_lockout_renders_page_with_429() {
    let app = TestApp::spawn(|_| {}).await;
    for _ in 0..10 {
        let res = app
            .client
            .post(app.url("/login"))
            .form(&[("password", "nope")])
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
    }
    // The right password is refused too, with the login page, not JSON.
    let res = app
        .client
        .post(app.url("/login"))
        .form(&[("password", "admin-pass")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 429);
    assert!(res.headers().get(SET_COOKIE).is_none());
    assert!(res.headers().contains_key("retry-after"));
    let body = res.text().await.unwrap();
    assert!(body.contains("Too many attempts, try again in 15 minutes"));
    assert!(body.contains("<form"));
}

async fn redirects_to_login(app: &TestApp, cookie: &str) -> bool {
    let res = app
        .client
        .get(app.url("/"))
        .header(COOKIE, cookie)
        .send()
        .await
        .unwrap();
    res.status() == 303 && res.headers()[LOCATION] == "/login"
}

#[tokio::test]
async fn logout_revokes_other_sessions() {
    let app = TestApp::spawn(|_| {}).await;
    let a = login(&app).await;
    let b = login(&app).await;
    assert!(!redirects_to_login(&app, &a).await);
    assert!(!redirects_to_login(&app, &b).await);
    let res = app
        .client
        .post(app.url("/logout"))
        .header(COOKIE, &a)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    assert!(redirects_to_login(&app, &a).await);
    assert!(redirects_to_login(&app, &b).await, "other session revoked");
}

/// Logout needs a session: an anonymous client (curl sends no Origin, so it
/// passes the same-origin check) must not be able to revoke every session.
#[tokio::test]
async fn anonymous_logout_revokes_nothing() {
    let app = TestApp::spawn(|_| {}).await;
    let a = login(&app).await;
    let res = app.client.post(app.url("/logout")).send().await.unwrap();
    assert_eq!(res.status(), 303);
    assert_eq!(res.headers()["location"], "/login");
    assert!(!redirects_to_login(&app, &a).await, "session survived");
}

#[tokio::test]
async fn logout_revocation_survives_restart() {
    let app = TestApp::spawn(|_| {}).await;
    let a = login(&app).await;
    let key = std::fs::read(app.dir.path().join("secret.key")).unwrap();
    app.client
        .post(app.url("/logout"))
        .header(COOKIE, &a)
        .send()
        .await
        .unwrap();
    let dir = app.shutdown().await;
    assert_eq!(key, std::fs::read(dir.path().join("secret.key")).unwrap());
    let app = TestApp::spawn_in(dir, ferroping::app::WriterMode::Normal, |_| {}).await;
    assert!(redirects_to_login(&app, &a).await);
}

#[tokio::test]
async fn password_change_revokes_sessions() {
    let app = TestApp::spawn(|_| {}).await;
    let old = login(&app).await;
    assert!(!redirects_to_login(&app, &old).await);
    let dir = app.shutdown().await;
    let app = TestApp::spawn_in(dir, ferroping::app::WriterMode::Normal, |c| {
        c.admin_password = Some("new-pass".into())
    })
    .await;
    assert!(redirects_to_login(&app, &old).await);
}

#[tokio::test]
async fn cross_origin_post_is_refused() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let id = api_create(&app, "victim").await;
    let del = |origin: Option<String>, fetch_site: Option<&'static str>| {
        let mut req = app
            .client
            .post(app.url(&format!("/checks/{id}/delete")))
            .header(COOKIE, &cookie);
        if let Some(o) = origin {
            req = req.header("Origin", o);
        }
        if let Some(s) = fetch_site {
            req = req.header("Sec-Fetch-Site", s);
        }
        req.send()
    };
    let res = del(Some("https://evil.example".into()), None)
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let body = res.text().await.unwrap();
    assert!(body.starts_with("cross-site request refused"), "{body}");
    assert!(
        body.contains("evil.example") && body.contains(&app.base),
        "{body}"
    );
    assert!(body.contains("FERROPING_BASE_URL"), "{body}");
    // A hostile, very long Origin is echoed only up to 256 characters.
    let long = format!("https://{}.example", "a".repeat(1000));
    let res = del(Some(long), None).await.unwrap();
    assert_eq!(res.status(), 403);
    let body = res.text().await.unwrap();
    assert!(
        body.contains(&"a".repeat(200)) && !body.contains(&"a".repeat(300)),
        "{}",
        body.len()
    );
    let res = del(None, Some("cross-site")).await.unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(app.count("SELECT COUNT(*) FROM checks").await, 1);
    // A cross-origin login form is refused too.
    let res = app
        .client
        .post(app.url("/login"))
        .header("Origin", "https://evil.example")
        .form(&[("password", "admin-pass")])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    let res = del(Some("null".into()), None).await.unwrap();
    assert_eq!(res.status(), 403);
    let res = del(None, Some("same-site")).await.unwrap();
    assert_eq!(res.status(), 403);
    assert_eq!(app.count("SELECT COUNT(*) FROM checks").await, 1);
    // No Origin, but the browser says same-origin: allowed.
    let res = del(None, Some("same-origin")).await.unwrap();
    assert_eq!(res.status(), 303);
    assert_eq!(app.count("SELECT COUNT(*) FROM checks").await, 0);
}

#[tokio::test]
async fn same_origin_post_is_allowed() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let id = api_create(&app, "victim").await;
    let res = app
        .client
        .post(app.url(&format!("/checks/{id}/delete")))
        .header(COOKIE, &cookie)
        .header("Origin", app.base.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    assert_eq!(app.count("SELECT COUNT(*) FROM checks").await, 0);
}

/// The value of `name=` in the first link of `html` that carries it.
fn query_param<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let start = html.find(&format!("{name}="))? + name.len() + 1;
    let rest = &html[start..];
    let end = rest.find(['"', '&']).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// The list shows 100 rows per page with a Next link, filters by `q` and
/// `status`, and the HTMX refresh asks for the same page and filter.
#[tokio::test]
async fn dashboard_partial_respects_page_and_filter() {
    let app = TestApp::spawn(|_| {}).await;
    for i in 0..105 {
        api_create(&app, &format!("job-{i:03}")).await;
    }
    let special = api_create(&app, "Special-Backup").await;
    let cookie = login(&app).await;

    // Page 1: job-000..job-099 and a link to the next page.
    let (s, page1) = get(&app, "/partials/checks", &cookie).await;
    assert_eq!(s, 200);
    assert!(page1.contains("job-000") && page1.contains("job-099"));
    assert!(!page1.contains("job-100"));
    let after = query_param(&page1, "after")
        .expect("a Next link")
        .to_string();

    // Page 2, through the full page: its refresh keeps the cursor.
    let (s, full2) = get(&app, &format!("/?after={after}"), &cookie).await;
    assert_eq!(s, 200);
    assert!(full2.contains(&format!("hx-get=\"/partials/checks?after={after}\"")));
    let (_, page2) = get(&app, &format!("/partials/checks?after={after}"), &cookie).await;
    assert!(page2.contains("job-100") && page2.contains("Special-Backup"));
    assert!(!page2.contains("job-000"));
    assert!(
        query_param(&page2, "after").is_none(),
        "last page has no Next"
    );

    // Search is a case-insensitive substring; the refresh keeps it.
    let (_, found) = get(&app, "/?q=backup", &cookie).await;
    assert!(found.contains("hx-get=\"/partials/checks?q=backup\""));
    let (_, part) = get(&app, "/partials/checks?q=backup", &cookie).await;
    assert!(part.contains("Special-Backup") && !part.contains("job-001"));

    // Status filter.
    app.client
        .post(app.url(&format!("/api/v1/checks/{special}/pause")))
        .bearer_auth("test-key")
        .send()
        .await
        .unwrap();
    let (_, paused) = get(&app, "/partials/checks?status=paused", &cookie).await;
    assert!(paused.contains("Special-Backup") && !paused.contains("job-000"));
    let (_, none) = get(&app, "/partials/checks?status=down&q=", &cookie).await;
    assert!(none.contains("No checks match"), "{none}");

    // A tampered cursor is refused.
    let (s, _) = get(&app, "/partials/checks?after=%21%21", &cookie).await;
    assert_eq!(s, 400);
}

/// Down checks are shown above the table on the first page, whatever their
/// name, so the 5 s refresh of page 1 never hides an outage on a later page.
#[tokio::test]
async fn down_checks_are_shown_first_on_page_one() {
    let app = TestApp::spawn(|_| {}).await;
    for i in 0..105 {
        api_create(&app, &format!("job-{i:03}")).await;
    }
    let zzz = api_create(&app, "zzz").await;
    let key = app.ping_key(zzz.parse().unwrap());
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}/fail")))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let cookie = login(&app).await;

    for path in ["/", "/partials/checks"] {
        let (s, body) = get(&app, path, &cookie).await;
        assert_eq!(s, 200);
        assert!(
            body.contains("class=\"down-first\""),
            "{path}: no Down block"
        );
        assert!(body.contains(">zzz</a>"), "{path}: zzz is not on page 1");
        assert!(!body.contains("job-100"), "{path}");
    }
    // Same search: the block follows `q`.
    let (_, other) = get(&app, "/partials/checks?q=job", &cookie).await;
    assert!(!other.contains(">zzz</a>"));
    // Not on later pages, nor when a status filter is chosen.
    let (_, page1) = get(&app, "/partials/checks", &cookie).await;
    let start = page1.find("after=").unwrap() + 6;
    let after = &page1[start..start + page1[start..].find(['"', '&']).unwrap()];
    let (_, page2) = get(&app, &format!("/partials/checks?after={after}"), &cookie).await;
    assert!(!page2.contains("class=\"down-first\""));
    let (_, up) = get(&app, "/partials/checks?status=new", &cookie).await;
    assert!(!up.contains("class=\"down-first\""));
}

/// A database failure on a dashboard page renders an HTML error page (not the
/// API's JSON), and keeps the underlying error text out of the response.
#[tokio::test]
async fn internal_error_renders_html() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let id = api_create(&app, "db-goes-away").await;
    // The check page reads its channels and ping history from the database;
    // with the pool closed, those reads fail. `close()` marks the pool closed
    // at once; its future (not awaited) would wait for the writer's
    // connection, which is never given back while the app runs.
    drop(app.state.pool.close());
    assert!(app.state.pool.is_closed());
    let res = app
        .client
        .get(app.url(&format!("/checks/{id}")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 500);
    let ct = res.headers()["content-type"].to_str().unwrap().to_string();
    assert!(ct.starts_with("text/html"), "{ct}");
    let body = res.text().await.unwrap();
    assert!(body.contains("<html"), "{body}");
    // sqlx says "attempted to acquire a connection on a closed pool".
    assert!(!body.contains("closed pool"), "{body}");
    assert!(!body.to_lowercase().contains("sqlx"), "{body}");
}

/// Guards the form-mode wiring: a validation error re-renders the form in the
/// mode it came from. The edit form keeps posting to its check (and has no
/// ping-key field); the new form keeps posting to the collection (and has one).
#[tokio::test]
async fn form_keeps_its_mode_after_a_validation_error() {
    let app = TestApp::spawn(|_| {}).await;
    let id = api_create(&app, "keep-mode").await;
    let cookie = login(&app).await;
    let bad = [
        ("name", "x"),
        ("schedule_kind", "cron"),
        ("cron", "nope"),
        ("tz", "UTC"),
        ("grace_secs", "60"),
        ("period_secs", "60"),
    ];
    let post = |path: String| {
        app.client
            .post(app.url(&path))
            .header(COOKIE, &cookie)
            .form(&bad)
            .send()
    };

    let res = post(format!("/checks/{id}")).await.unwrap();
    assert_eq!(res.status(), 400);
    let edit = res.text().await.unwrap();
    assert!(edit.contains(&format!(r#"action="/checks/{id}""#)));
    assert!(edit.contains("Edit check"));
    assert!(!edit.contains(r#"name="ping_key""#));

    let res = post("/checks".into()).await.unwrap();
    assert_eq!(res.status(), 400);
    let new = res.text().await.unwrap();
    assert!(new.contains(r#"action="/checks""#));
    assert!(new.contains("New check"));
    assert!(new.contains(r#"name="ping_key""#));
}

/// Every dashboard 404 is the HTML error page, not a bare text body.
#[tokio::test]
async fn unknown_check_is_an_html_404() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let missing = uuid::Uuid::new_v4();
    let form = [
        ("name", "x"),
        ("schedule_kind", "period"),
        ("period_secs", "60"),
        ("grace_secs", "60"),
    ];
    let mut responses = Vec::new();
    for path in [
        format!("/checks/{missing}"),
        format!("/checks/{missing}/edit"),
    ] {
        responses.push(
            app.client
                .get(app.url(&path))
                .header(COOKIE, &cookie)
                .send()
                .await
                .unwrap(),
        );
    }
    responses.push(
        app.client
            .post(app.url(&format!("/checks/{missing}")))
            .header(COOKIE, &cookie)
            .form(&form)
            .send()
            .await
            .unwrap(),
    );
    responses.push(
        app.client
            .post(app.url(&format!("/channels/{missing}/test")))
            .header(COOKIE, &cookie)
            .send()
            .await
            .unwrap(),
    );
    for res in responses {
        assert_eq!(res.status(), 404);
        let ct = res.headers()[reqwest::header::CONTENT_TYPE]
            .to_str()
            .unwrap();
        assert!(ct.starts_with("text/html"), "content type was {ct}");
    }
}

/// A query string the list cannot parse (here a repeated field) gets the
/// dashboard's HTML error page, not axum's plain-text rejection.
#[tokio::test]
async fn bad_list_query_is_an_html_error() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    for path in ["/?q=a&q=b", "/partials/checks?q=a&q=b"] {
        let (status, body) = get(&app, path, &cookie).await;
        assert_eq!(status, 400, "{path}");
        assert!(body.contains("Back to the checks"), "{path}: {body}");
    }
}

/// A row that cannot be decoded at startup is skipped; the list page says so,
/// above the auto-refreshed table so the 5 s refresh never duplicates it.
#[tokio::test]
async fn list_warns_when_check_rows_could_not_be_loaded() {
    const BANNER: &str = "could not be loaded at startup";
    let app = TestApp::spawn(|_| {}).await;
    let id = api_create(&app, "will-break").await;
    let cookie = login(&app).await;
    let (_, body) = get(&app, "/", &cookie).await;
    assert!(!body.contains(BANNER), "no banner when the count is 0");

    sqlx::query("UPDATE checks SET schedule_kind = 'cron', cron_expr = 'not a cron' WHERE id = ?")
        .bind(&id)
        .execute(&app.state.pool)
        .await
        .unwrap();
    let dir = app.shutdown().await;
    let app = TestApp::spawn_in(dir, ferroping::app::WriterMode::Normal, |_| {}).await;
    let cookie = login(&app).await;
    let (status, body) = get(&app, "/", &cookie).await;
    assert_eq!(status, 200);
    assert!(
        body.contains("1 check could not be loaded at startup and receives no pings"),
        "{body}"
    );
    assert!(body.contains("docs/operations.md"));
    // The refreshed fragment replaces only the table, so it carries no banner.
    let (_, partial) = get(&app, "/partials/checks", &cookie).await;
    assert!(!partial.contains(BANNER));
}

/// The status badges sit next to the list, so the 5 s refresh has to carry
/// them too: the partial answers with the table plus an out-of-band badge
/// block, and the full page has the block exactly once.
#[tokio::test]
async fn partial_refreshes_status_counts() {
    let app = TestApp::spawn(|_| {}).await;
    let id = api_create(&app, "counted").await;
    let cookie = login(&app).await;
    let (_, before) = get(&app, "/partials/checks", &cookie).await;
    assert!(before.contains("new 1"), "{before}");
    assert!(before.contains("up 0"), "{before}");
    let key = app.ping_key(id.parse().unwrap());
    let res = app
        .client
        .get(app.url(&format!("/ping/{key}")))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let (_, after) = get(&app, "/partials/checks", &cookie).await;
    assert!(after.contains("hx-swap-oob=\"true\""), "{after}");
    assert!(after.contains("up 1"), "{after}");
    assert!(after.contains("new 0"), "{after}");
    assert!(after.contains("href=\"/?status=up\""), "{after}");
    let (_, full) = get(&app, "/", &cookie).await;
    assert_eq!(full.matches("id=\"status-counts\"").count(), 1);
    assert!(!full.contains("hx-swap-oob"), "{full}");
}

/// Testing a channel redirects (POST/Redirect/Get), so a reload of the
/// resulting page cannot send a second test notification.
#[tokio::test]
async fn channel_test_redirects_and_shows_result() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url("/channels"))
        .header(COOKIE, &cookie)
        .form(&[
            ("name", "hook"),
            ("kind", "webhook"),
            ("url", server.uri().as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let ch = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap()[0]
        .id
        .to_string();
    let res = app
        .client
        .post(app.url(&format!("/channels/{ch}/test")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let loc = res.headers()[LOCATION].to_str().unwrap().to_string();
    assert!(loc.starts_with("/channels?"), "{loc}");
    let (s, body) = get(&app, &loc, &cookie).await;
    assert_eq!(s, 200);
    assert!(body.contains("Test notification sent."), "{body}");
    // The plain page and an unknown value show no message.
    let (_, plain) = get(&app, "/channels", &cookie).await;
    assert!(!plain.contains("Test notification sent."));
    let (_, junk) = get(&app, "/channels?test=%3Cb%3Ex", &cookie).await;
    assert!(!junk.contains("<b>x"), "{junk}");
}

#[tokio::test]
async fn channel_test_failure_shows_error_after_redirect() {
    // Nothing listens on port 9, so the delivery fails.
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let cookie = login(&app).await;
    app.client
        .post(app.url("/channels"))
        .header(COOKIE, &cookie)
        .form(&[
            ("name", "dead"),
            ("kind", "webhook"),
            ("url", "http://127.0.0.1:9/"),
        ])
        .send()
        .await
        .unwrap();
    let ch = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap()[0]
        .id
        .to_string();
    let res = app
        .client
        .post(app.url(&format!("/channels/{ch}/test")))
        .header(COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let loc = res.headers()[LOCATION].to_str().unwrap().to_string();
    let (_, body) = get(&app, &loc, &cookie).await;
    assert!(body.contains("Test failed"), "{body}");
    assert!(!body.contains("Test notification sent."), "{body}");
}

/// The edit page never shows a channel's secret, shows only the fields of the
/// channel's kind, and an empty secret field keeps the stored one.
#[tokio::test]
async fn channel_edit_keeps_the_secret_and_never_shows_it() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url("/channels"))
        .header(COOKIE, &cookie)
        .header("Origin", &app.base)
        .form(&[
            ("name", "tg"),
            ("kind", "telegram"),
            ("bot_token", "123456:SECRET"),
            ("chat_id", "-1001"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let id = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap()[0]
        .id;

    let (status, page) = get(&app, &format!("/channels/{id}/edit"), &cookie).await;
    assert_eq!(status, 200);
    assert!(!page.contains("SECRET"), "the token is never shown");
    assert!(page.contains("123456:***"), "its hidden form is the hint");
    assert!(page.contains("-1001"));
    assert!(
        !page.contains("name=\"webhook_url\""),
        "only telegram fields"
    );

    let res = app
        .client
        .post(app.url(&format!("/channels/{id}")))
        .header(COOKIE, &cookie)
        .header("Origin", &app.base)
        .form(&[
            ("name", "tg2"),
            ("kind", "slack"), // ignored: the kind cannot change
            ("bot_token", ""),
            ("chat_id", "-1002"),
            ("message_thread_id", "42"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let row = ferroping::db::channels::get(&app.state.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.name, "tg2");
    assert_eq!(row.kind.as_str(), "telegram");
    assert_eq!(row.config["bot_token"], "123456:SECRET");
    assert_eq!(row.config["chat_id"], "-1002");
    assert_eq!(row.config["message_thread_id"], 42);

    // A bad value re-renders the form without the typed secret.
    let res = app
        .client
        .post(app.url(&format!("/channels/{id}")))
        .header(COOKIE, &cookie)
        .header("Origin", &app.base)
        .form(&[
            ("name", "tg2"),
            ("bot_token", "999:TYPED"),
            ("chat_id", "-1002"),
            ("message_thread_id", "abc"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let page = res.text().await.unwrap();
    assert!(page.contains("topic id must be a number"));
    assert!(!page.contains("TYPED"));
}

/// Config keys the edit form does not show (here a Telegram `api_base`, set
/// through the API) survive an edit; an emptied topic id is removed.
#[tokio::test]
async fn channel_edit_keeps_fields_the_form_does_not_show() {
    let app = TestApp::spawn(|c| c.allow_private_targets = true).await;
    let cookie = login(&app).await;
    let res = app
        .client
        .post(app.url("/api/v1/channels"))
        .bearer_auth("test-key")
        .json(&json!({"name": "tg", "kind": "telegram", "config": {
            "bot_token": "1:T", "chat_id": "-1", "message_thread_id": 5,
            "api_base": "http://127.0.0.1:9"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let id = ferroping::db::channels::list(&app.state.pool)
        .await
        .unwrap()[0]
        .id;
    let res = app
        .client
        .post(app.url(&format!("/channels/{id}")))
        .header(COOKIE, &cookie)
        .header("Origin", &app.base)
        .form(&[
            ("name", "tg"),
            ("bot_token", ""),
            ("chat_id", "-2"),
            ("message_thread_id", ""),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 303);
    let row = ferroping::db::channels::get(&app.state.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.config["api_base"], "http://127.0.0.1:9");
    assert_eq!(row.config["bot_token"], "1:T");
    assert_eq!(row.config["chat_id"], "-2");
    assert!(
        row.config.get("message_thread_id").is_none(),
        "{}",
        row.config
    );
}

/// The check form always has a Notify section: with no channel yet it links to
/// the new-channel form, so the feature is visible before the first channel.
#[tokio::test]
async fn check_form_shows_notify_even_without_channels() {
    let app = TestApp::spawn(|_| {}).await;
    let cookie = login(&app).await;
    let (_, page) = get(&app, "/checks/new", &cookie).await;
    assert!(page.contains("<legend>Notify</legend>"), "{page}");
    assert!(page.contains(r#"href="/channels/new""#), "{page}");
    assert!(!page.contains(r#"name="channels""#), "{page}");

    let res = app
        .client
        .post(app.url("/api/v1/channels"))
        .bearer_auth("test-key")
        .json(&json!({"name": "hook", "kind": "webhook",
            "config": {"url": "https://example.com/hook"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let (_, page) = get(&app, "/checks/new", &cookie).await;
    assert!(page.contains(r#"name="channels""#), "{page}");
    assert!(!page.contains(r#"href="/channels/new""#), "{page}");
}

/// The dark/light switch is on every page (signed in or not), and the script that applies the
/// saved choice runs before the first paint: not deferred, and ahead of the CSS.
#[tokio::test]
async fn pages_have_the_theme_switch_and_versioned_assets() {
    let app = TestApp::spawn(|_| {}).await;
    let html = app
        .client
        .get(app.url("/login"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        html.matches(r#"<input id="theme" type="checkbox" role="switch""#)
            .count(),
        1
    );
    // Dark is the default: the page does not ask for light by itself.
    assert!(!html.contains("data-theme"));
    let script = html.find(r#"<script src="/static/theme.js?v="#).unwrap();
    let css = html.find(r#"href="/static/app.css?v="#).unwrap();
    assert!(script < css);
    assert!(!html[script..css].contains("defer"));

    // Every versioned URL is served.
    let urls: Vec<&str> = html
        .split('"')
        .filter(|part| part.starts_with("/static/") && part.contains("?v="))
        .collect();
    assert_eq!(urls.len(), 4, "{urls:?}");
    for url in urls {
        let res = app.client.get(app.url(url)).send().await.unwrap();
        assert_eq!(res.status(), 200, "{url}");
    }
}
