//! The web dashboard: server-rendered HTML (askama templates) plus a little
//! HTMX for auto-refreshing the check list. No JavaScript build step.
//!
//! Rust concepts shown here:
//! - `#[derive(Template)]`: askama compiles each template into Rust code at build
//!   time, so a typo in a variable name is a compile error, and values are
//!   HTML-escaped automatically.
//! - Small "view model" structs that hold display-ready strings, keeping logic
//!   out of templates.
//! - `Option<String>` query fields normalised once (`""` means "not set"), so
//!   the rest of the code never has to tell an empty filter from a missing one.
//! - `TryFrom<&CheckForm> for NewCheck`: turning a browser form (all strings)
//!   into a typed service input can fail, and `try_from` says so in its type.

pub mod auth;

use askama::Template;
use std::net::SocketAddr;
use std::time::Instant;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use axum_extra::extract::PrivateCookieJar;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use self::auth::{Session, end_session, password_ok, start_session};
use super::error::DashboardError;
use super::rate_limit::limiter_key;
use crate::app::AppState;
use crate::db;
use crate::db::channels::{ChannelKind, ChannelRow};
use crate::model::{Check, Schedule, Status};
use crate::schedule;
use crate::service::ServiceError;
use crate::service::channels::{NewChannel, create_channel, delete_channel, test_channel};
use crate::service::checks::{
    CheckChanges, DEFAULT_GRACE_SECS, DEFAULT_PERIOD_SECS, NewCheck, ScheduleInput, create_check,
    delete_check, list_page, pause_check, update_check,
};
use crate::state::ListFilter;

pub fn routes(state: AppState) -> Router<AppState> {
    // Every state-changing route (POST) goes through the same-origin check; the
    // login form too, since login CSRF is a real attack.
    let posts = Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/checks", post(create_check_form))
        .route("/checks/{id}", post(update_check_form))
        .route("/checks/{id}/pause", post(pause_form))
        .route("/checks/{id}/delete", post(delete_form))
        .route("/channels", post(create_channel_form))
        .route("/channels/{id}/delete", post(delete_channel_form))
        .route("/channels/{id}/test", post(test_channel_form))
        .layer(axum::middleware::from_fn_with_state(
            state,
            auth::require_same_origin,
        ));
    Router::new()
        .merge(posts)
        .route("/login", get(login_page))
        .route("/", get(index))
        .route("/partials/checks", get(checks_partial))
        .route("/checks/new", get(new_check_page))
        .route("/checks/{id}", get(check_page))
        .route("/checks/{id}/edit", get(edit_check_page))
        .route("/channels", get(channels_page))
        .route("/channels/new", get(new_channel_page))
        .route("/static/{file}", get(static_file))
}

// ---------- helpers ----------

fn render<T: Template>(t: &T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "template error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn render_status<T: Template>(status: StatusCode, t: &T) -> Response {
    let mut r = render(t);
    *r.status_mut() = status;
    r
}

/// "5m", "3h", "2d" — compact human durations.
fn human(secs: i64) -> String {
    let s = secs.abs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

fn ago(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> String {
    match t {
        None => "never".into(),
        Some(t) => format!("{} ago", human((now - t).num_seconds())),
    }
}

fn until(now: DateTime<Utc>, t: Option<DateTime<Utc>>) -> String {
    match t {
        None => "—".into(),
        Some(t) if t <= now => "overdue".into(),
        Some(t) => format!("in {}", human((t - now).num_seconds())),
    }
}

fn describe_schedule(s: &Schedule) -> String {
    match s {
        Schedule::Period { period } => format!("every {}", human(period.num_seconds())),
        Schedule::Cron { expr, tz, .. } => format!("cron \"{expr}\" ({})", tz.name()),
    }
}

fn parse_id(s: &str) -> Option<Uuid> {
    s.parse().ok()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

// ---------- view models ----------

pub struct CheckRow {
    pub id: String,
    pub name: String,
    pub tags: String,
    pub status: &'static str,
    pub schedule: String,
    pub last_ping: String,
    pub next_due: String,
}

impl CheckRow {
    fn new(c: &Check, now: DateTime<Utc>) -> CheckRow {
        CheckRow {
            id: c.id.to_string(),
            name: c.name.clone(),
            tags: c.tags.join(" "),
            status: c.status.as_str(),
            schedule: describe_schedule(&c.schedule),
            last_ping: ago(now, c.last_ping_at),
            next_due: until(now, schedule::deadline(c)),
        }
    }
}

/// Rows per page of the check list.
const DASHBOARD_PAGE: usize = 100;

/// The list's query string: `q` (search), `status` and `after` (cursor).
/// An HTML form sends empty fields as `q=`; those count as "not set".
#[derive(Deserialize, Default)]
struct ListParams {
    q: Option<String>,
    status: Option<String>,
    after: Option<String>,
}

impl ListParams {
    fn normalised(self) -> ListParams {
        let set = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        ListParams {
            q: set(self.q).map(|s| s.trim().to_string()),
            status: set(self.status),
            after: set(self.after),
        }
    }

    /// `q` and `status` as a query string, without the cursor.
    fn filter_query(&self) -> String {
        let mut qs = form_urlencoded::Serializer::new(String::new());
        if let Some(q) = &self.q {
            qs.append_pair("q", q);
        }
        if let Some(s) = &self.status {
            qs.append_pair("status", s);
        }
        qs.finish()
    }
}

/// `path` with `query` appended, or bare `path` when the query is empty.
fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// `a&b`, skipping empty parts.
fn join_query(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}&{b}"),
    }
}

/// One page of the check list, ready for `checks_table.html`.
pub struct ListView {
    pub rows: Vec<CheckRow>,
    /// A search or status filter is active (changes the empty-list message).
    pub filtered: bool,
    /// Link to the next page, if there is one.
    pub next_url: Option<String>,
    /// Link back to the first page, when not on it. A cursor only points
    /// forward, so "first page" replaces a "previous" link.
    pub first_url: Option<String>,
    /// Down checks matching `q`, shown above the table on the first page
    /// (no cursor, no status filter). The table is in name order, so on a
    /// large install a Down check could otherwise be many pages deep.
    pub down: Vec<CheckRow>,
    /// When `down` is truncated: how many there are, and the link to see all.
    pub down_more: Option<(usize, String)>,
    /// What the 5 s HTMX refresh requests: the same page and filter.
    pub partial_url: String,
    pub q: String,
    pub status: String,
}

fn list_view(state: &AppState, params: ListParams) -> Result<ListView, ServiceError> {
    let p = params.normalised();
    let status = p
        .status
        .as_deref()
        .map(str::parse::<Status>)
        .transpose()
        .map_err(|e| ServiceError::Invalid(format!("status: {e}")))?;
    let filter = ListFilter {
        status,
        tag: None,
        q: p.q.clone(),
    };
    let (checks, next) = list_page(state, &filter, p.after.as_deref(), DASHBOARD_PAGE)?;
    let now = state.clock.now();
    let (mut down, mut down_more) = (Vec::new(), None);
    if p.after.is_none() && p.status.is_none() {
        let down_filter = ListFilter {
            status: Some(Status::Down),
            ..filter.clone()
        };
        let (checks, more) = list_page(state, &down_filter, None, DASHBOARD_PAGE)?;
        down = checks.iter().map(|c| CheckRow::new(c, now)).collect();
        if more.is_some() {
            let all_down = ListParams {
                q: p.q.clone(),
                status: Some(Status::Down.as_str().to_string()),
                after: None,
            };
            down_more = Some((
                state.registry.count(&down_filter),
                with_query("/", &all_down.filter_query()),
            ));
        }
    }
    let filter_qs = p.filter_query();
    let cursor_qs = |c: &str| {
        form_urlencoded::Serializer::new(String::new())
            .append_pair("after", c)
            .finish()
    };
    let here = join_query(
        &filter_qs,
        &p.after.as_deref().map(cursor_qs).unwrap_or_default(),
    );
    Ok(ListView {
        rows: checks.iter().map(|c| CheckRow::new(c, now)).collect(),
        filtered: p.q.is_some() || p.status.is_some(),
        next_url: next.map(|c| with_query("/", &join_query(&filter_qs, &cursor_qs(&c)))),
        first_url: p.after.is_some().then(|| with_query("/", &filter_qs)),
        down,
        down_more,
        partial_url: with_query("/partials/checks", &here),
        q: p.q.unwrap_or_default(),
        status: p.status.unwrap_or_default(),
    })
}

// ---------- login ----------

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    enabled: bool,
    error: Option<String>,
}

async fn login_page(State(state): State<AppState>) -> Response {
    render(&LoginPage {
        enabled: state.cfg.admin_password.is_some(),
        error: None,
    })
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(
    State(state): State<AppState>,
    parts: Parts,
    jar: PrivateCookieJar,
    Form(f): Form<LoginForm>,
) -> Response {
    // `ConnectInfo` is absent over a Unix socket, hence the `Option`.
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let ip = limiter_key(peer, &parts.headers, &state.cfg.trusted_proxies);
    // Before comparing: a locked IP is refused even with the right password.
    if let Err(wait) = state.auth_failures.check(ip, Instant::now()) {
        let minutes = wait.as_secs().div_ceil(60).max(1);
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        let mut res = render_status(
            StatusCode::TOO_MANY_REQUESTS,
            &LoginPage {
                enabled: state.cfg.admin_password.is_some(),
                error: Some(format!("Too many attempts, try again in {minutes} {unit}.")),
            },
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, wait.as_secs().max(1).into());
        return res;
    }
    if password_ok(&state.cfg, &f.password) {
        state.auth_failures.succeed(ip);
        (start_session(&state, jar), Redirect::to("/")).into_response()
    } else {
        tracing::warn!(ip = %ip, "failed dashboard login");
        state.auth_failures.fail(ip, Instant::now());
        render_status(
            StatusCode::UNAUTHORIZED,
            &LoginPage {
                enabled: state.cfg.admin_password.is_some(),
                error: Some("Wrong password.".into()),
            },
        )
    }
}

async fn logout(State(state): State<AppState>, jar: PrivateCookieJar) -> Response {
    // Revokes every session, not just this one: there is a single admin.
    if let Err(e) = auth::revoke_all_sessions(&state).await {
        tracing::error!(error = %e, "persisting the session epoch failed");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    (end_session(jar), Redirect::to("/login")).into_response()
}

// ---------- checks ----------

#[derive(Template)]
#[template(path = "checks.html")]
struct ChecksPage {
    list: ListView,
    counts: Vec<(&'static str, usize)>,
    /// `(value, selected)` for the status filter's options.
    statuses: Vec<(&'static str, bool)>,
}

#[derive(Template)]
#[template(path = "checks_table.html")]
struct ChecksTable {
    list: ListView,
}

async fn index(
    _s: Session,
    State(state): State<AppState>,
    Query(params): Query<ListParams>,
) -> Result<Response, DashboardError> {
    let list = list_view(&state, params)?;
    let counts = state
        .registry
        .count_by_status()
        .iter()
        .map(|(s, n)| (s.as_str(), *n))
        .collect();
    let statuses = Status::ALL
        .iter()
        .map(|s| (s.as_str(), s.as_str() == list.status))
        .collect();
    Ok(render(&ChecksPage {
        list,
        counts,
        statuses,
    }))
}

async fn checks_partial(
    _s: Session,
    State(state): State<AppState>,
    Query(params): Query<ListParams>,
) -> Result<Response, DashboardError> {
    let list = list_view(&state, params)?;
    Ok(render(&ChecksTable { list }))
}

pub struct PingRow {
    pub kind: String,
    pub at: String,
    pub ago: String,
    pub remote_addr: String,
    pub duration: String,
    pub body: String,
}

pub struct FlipRow {
    pub from: &'static str,
    pub to: &'static str,
    pub at: String,
    pub reason: String,
}

#[derive(Template)]
#[template(path = "check_detail.html")]
struct CheckPage {
    row: CheckRow,
    description: String,
    ping_url: String,
    grace: String,
    last_duration: String,
    n_pings: i64,
    channels: Vec<String>,
    pings: Vec<PingRow>,
    flips: Vec<FlipRow>,
}

async fn check_page(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let Some(check) = parse_id(&id).and_then(|id| state.registry.get(&id)) else {
        return Ok(not_found());
    };
    let now = state.clock.now();
    let all_channels = db::channels::list(&state.pool).await?;
    let pings = db::pings::list_for_check(&state.pool, check.id, 50)
        .await?
        .into_iter()
        .map(|p| PingRow {
            kind: match p.kind.exit_code() {
                Some(c) => format!("exit {c}"),
                None => p.kind.as_str().to_string(),
            },
            at: p.at.format("%Y-%m-%d %H:%M:%S").to_string(),
            ago: ago(now, Some(p.at)),
            remote_addr: p.remote_addr.unwrap_or_default(),
            duration: p.duration_ms.map(|d| format!("{d} ms")).unwrap_or_default(),
            body: p.body,
        })
        .collect();
    let flips = db::pings::list_flips(&state.pool, check.id, 20)
        .await?
        .into_iter()
        .map(|f| FlipRow {
            from: f.from.as_str(),
            to: f.to.as_str(),
            at: f.at.format("%Y-%m-%d %H:%M:%S").to_string(),
            reason: f.reason,
        })
        .collect();
    Ok(render(&CheckPage {
        row: CheckRow::new(&check, now),
        description: check.description.clone(),
        // The owner needs the secret key to set up the job; this page is
        // behind the login.
        ping_url: format!("{}/ping/{}", state.cfg.base(), check.ping_key),
        grace: human(check.grace.num_seconds()),
        last_duration: check
            .last_duration_ms
            .map(|d| format!("{d} ms"))
            .unwrap_or_else(|| "—".into()),
        n_pings: check.n_pings,
        channels: all_channels
            .iter()
            .filter(|c| check.channel_ids.contains(&c.id))
            .map(|c| format!("{} ({})", c.name, c.kind))
            .collect(),
        pings,
        flips,
    }))
}

pub struct ChannelOption {
    pub id: String,
    pub label: String,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "check_form.html")]
struct CheckFormPage {
    action: String,
    title: String,
    form: CheckForm,
    channels: Vec<ChannelOption>,
    error: Option<String>,
    /// Creating (not editing): only then can a ping key be chosen.
    is_new: bool,
}

/// The check form, as submitted by the browser.
#[derive(Debug, Clone, Deserialize)]
pub struct CheckForm {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: String,
    pub schedule_kind: String,
    #[serde(default)]
    pub period_secs: String,
    #[serde(default)]
    pub cron: String,
    #[serde(default)]
    pub tz: String,
    #[serde(default)]
    pub grace_secs: String,
    #[serde(default)]
    pub channels: Vec<String>,
    /// Optional, creation only: keep an existing ping URL's key.
    #[serde(default)]
    pub ping_key: String,
}

impl CheckForm {
    fn blank() -> CheckForm {
        CheckForm {
            name: String::new(),
            description: String::new(),
            tags: String::new(),
            schedule_kind: "period".into(),
            period_secs: DEFAULT_PERIOD_SECS.to_string(),
            cron: "0 * * * *".into(),
            tz: "UTC".into(),
            grace_secs: DEFAULT_GRACE_SECS.to_string(),
            channels: Vec::new(),
            ping_key: String::new(),
        }
    }

    fn from_check(c: &Check) -> CheckForm {
        let mut f = CheckForm::blank();
        f.name = c.name.clone();
        f.description = c.description.clone();
        f.tags = c.tags.join(" ");
        f.grace_secs = c.grace.num_seconds().to_string();
        match &c.schedule {
            Schedule::Period { period } => {
                f.schedule_kind = "period".into();
                f.period_secs = period.num_seconds().to_string();
            }
            Schedule::Cron { expr, tz, .. } => {
                f.schedule_kind = "cron".into();
                f.cron = expr.clone();
                f.tz = tz.name().to_string();
            }
        }
        f.channels = c.channel_ids.iter().map(Uuid::to_string).collect();
        f
    }

    fn number(field: &str, v: &str) -> Result<i64, ServiceError> {
        v.trim().parse().map_err(|_| {
            ServiceError::Invalid(format!("{field} must be a whole number of seconds"))
        })
    }

    fn schedule(&self) -> Result<ScheduleInput, ServiceError> {
        Ok(match self.schedule_kind.as_str() {
            "cron" => ScheduleInput::Cron {
                cron: self.cron.trim().to_string(),
                tz: self.tz.trim().to_string(),
            },
            _ => ScheduleInput::Period {
                period_secs: Self::number("period", &self.period_secs)?,
            },
        })
    }

    fn channel_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        self.channels
            .iter()
            .map(|s| {
                s.parse()
                    .map_err(|_| ServiceError::Invalid("bad channel id".into()))
            })
            .collect()
    }
}

/// Parse the form's strings into a service input. Only the shape is checked
/// here (numbers, UUIDs); the service validates the values.
impl TryFrom<&CheckForm> for NewCheck {
    type Error = ServiceError;

    fn try_from(f: &CheckForm) -> Result<Self, Self::Error> {
        let ping_key = match f.ping_key.trim() {
            "" => None,
            k => Some(
                k.parse()
                    .map_err(|_| ServiceError::Invalid("ping key must be a UUID".into()))?,
            ),
        };
        Ok(NewCheck {
            ping_key,
            name: f.name.clone(),
            description: Some(f.description.clone()),
            tags: Some(vec![f.tags.clone()]),
            schedule: Some(f.schedule()?),
            grace_secs: Some(CheckForm::number("grace", &f.grace_secs)?),
            channels: Some(f.channel_ids()?),
        })
    }
}

/// The edit form sends every field, so every field is changed.
impl TryFrom<&CheckForm> for CheckChanges {
    type Error = ServiceError;

    fn try_from(f: &CheckForm) -> Result<Self, Self::Error> {
        let c = NewCheck::try_from(f)?;
        Ok(CheckChanges {
            name: Some(c.name),
            description: c.description,
            tags: c.tags,
            schedule: c.schedule,
            grace_secs: c.grace_secs,
            channels: c.channels,
        })
    }
}

async fn channel_options(
    state: &AppState,
    selected: &[String],
) -> Result<Vec<ChannelOption>, DashboardError> {
    Ok(db::channels::list(&state.pool)
        .await?
        .into_iter()
        .map(|c| ChannelOption {
            selected: selected.contains(&c.id.to_string()),
            id: c.id.to_string(),
            label: format!("{} ({})", c.name, c.kind),
        })
        .collect())
}

async fn form_page(
    state: &AppState,
    action: String,
    title: &str,
    form: CheckForm,
    error: Option<String>,
) -> Result<Response, DashboardError> {
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let channels = channel_options(state, &form.channels).await?;
    // The create form posts to the collection; edit forms post to one check.
    let is_new = action == "/checks";
    Ok(render_status(
        status,
        &CheckFormPage {
            is_new,
            action,
            title: title.to_string(),
            form,
            channels,
            error,
        },
    ))
}

async fn new_check_page(
    _s: Session,
    State(state): State<AppState>,
) -> Result<Response, DashboardError> {
    form_page(
        &state,
        "/checks".into(),
        "New check",
        CheckForm::blank(),
        None,
    )
    .await
}

async fn create_check_form(
    _s: Session,
    State(state): State<AppState>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<CheckForm>,
) -> Result<Response, DashboardError> {
    let result = match NewCheck::try_from(&form) {
        Ok(input) => create_check(&state, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(c) => Ok(Redirect::to(&format!("/checks/{}", c.id)).into_response()),
        Err(ServiceError::Invalid(msg)) | Err(ServiceError::Conflict(msg)) => {
            form_page(&state, "/checks".into(), "New check", form, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

async fn edit_check_page(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let Some(check) = parse_id(&id).and_then(|id| state.registry.get(&id)) else {
        return Ok(not_found());
    };
    form_page(
        &state,
        format!("/checks/{}", check.id),
        "Edit check",
        CheckForm::from_check(&check),
        None,
    )
    .await
}

async fn update_check_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<CheckForm>,
) -> Result<Response, DashboardError> {
    let Some(id) = parse_id(&id) else {
        return Ok(not_found());
    };
    let result = match CheckChanges::try_from(&form) {
        Ok(input) => update_check(&state, id, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(_) => Ok(Redirect::to(&format!("/checks/{id}")).into_response()),
        Err(ServiceError::Invalid(msg)) => {
            form_page(
                &state,
                format!("/checks/{id}"),
                "Edit check",
                form,
                Some(msg),
            )
            .await
        }
        Err(e) => Err(e.into()),
    }
}

async fn pause_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    pause_check(&state, id).await?;
    Ok(Redirect::to(&format!("/checks/{id}")).into_response())
}

async fn delete_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    delete_check(&state, id).await?;
    Ok(Redirect::to("/").into_response())
}

// ---------- channels ----------

pub struct ChannelItem {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub target: String,
}

impl From<&ChannelRow> for ChannelItem {
    fn from(c: &ChannelRow) -> Self {
        // Show where it goes without revealing secrets (tokens, webhook keys).
        let target = match c.kind {
            ChannelKind::Telegram => {
                format!("chat {}", c.config["chat_id"].as_str().unwrap_or("?"))
            }
            _ => {
                let url = c.config["url"]
                    .as_str()
                    .or_else(|| c.config["webhook_url"].as_str())
                    .unwrap_or("");
                url.split('/').take(3).collect::<Vec<_>>().join("/")
            }
        };
        ChannelItem {
            id: c.id.to_string(),
            name: c.name.clone(),
            kind: c.kind.as_str(),
            target,
        }
    }
}

#[derive(Template)]
#[template(path = "channels.html")]
struct ChannelsPage {
    channels: Vec<ChannelItem>,
    flash: Option<String>,
}

async fn channels_page(
    _s: Session,
    State(state): State<AppState>,
) -> Result<Response, DashboardError> {
    let channels = db::channels::list(&state.pool).await?;
    Ok(render(&ChannelsPage {
        channels: channels.iter().map(ChannelItem::from).collect(),
        flash: None,
    }))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelForm {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
}

/// One form for every kind; only the fields of the chosen kind are used.
impl TryFrom<&ChannelForm> for NewChannel {
    type Error = ServiceError;

    fn try_from(f: &ChannelForm) -> Result<Self, Self::Error> {
        let kind: ChannelKind = f
            .kind
            .parse()
            .map_err(|_| ServiceError::Invalid("unknown channel kind".into()))?;
        let config = match kind {
            ChannelKind::Webhook => serde_json::json!({ "url": f.url.trim() }),
            ChannelKind::Telegram => serde_json::json!({
                "bot_token": f.bot_token.trim(),
                "chat_id": f.chat_id.trim(),
            }),
            ChannelKind::Slack | ChannelKind::Discord => {
                serde_json::json!({ "webhook_url": f.webhook_url.trim() })
            }
        };
        Ok(NewChannel {
            name: f.name.clone(),
            kind,
            config,
        })
    }
}

#[derive(Template)]
#[template(path = "channel_form.html")]
struct ChannelFormPage {
    form: ChannelForm,
    error: Option<String>,
}

async fn new_channel_page(_s: Session) -> Response {
    render(&ChannelFormPage {
        form: ChannelForm {
            kind: "webhook".into(),
            ..Default::default()
        },
        error: None,
    })
}

async fn create_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Form(form): Form<ChannelForm>,
) -> Result<Response, DashboardError> {
    let result = match NewChannel::try_from(&form) {
        Ok(input) => create_channel(&state, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(_) => Ok(Redirect::to("/channels").into_response()),
        Err(ServiceError::Invalid(msg)) => Ok(render_status(
            StatusCode::BAD_REQUEST,
            &ChannelFormPage {
                form,
                error: Some(msg),
            },
        )),
        Err(e) => Err(e.into()),
    }
}

async fn delete_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    delete_channel(&state, id).await?;
    Ok(Redirect::to("/channels").into_response())
}

async fn test_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    let flash = match test_channel(&state, id).await {
        Ok(()) => "Test notification sent.".to_string(),
        Err(ServiceError::NotFound) => return Ok(not_found()),
        Err(e) => format!("Test failed: {e}"),
    };
    let channels = db::channels::list(&state.pool).await?;
    Ok(render(&ChannelsPage {
        channels: channels.iter().map(ChannelItem::from).collect(),
        flash: Some(flash),
    }))
}

// ---------- static files ----------

const HTMX: &[u8] = include_bytes!("../../../static/htmx.min.js");
const CSS: &[u8] = include_bytes!("../../../static/app.css");
const APP_JS: &[u8] = include_bytes!("../../../static/app.js");

async fn static_file(Path(file): Path<String>) -> Response {
    let (body, mime) = match file.as_str() {
        "htmx.min.js" => (HTMX, "text/javascript; charset=utf-8"),
        "app.css" => (CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        _ => return not_found(),
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    #[test]
    fn human_durations() {
        assert_eq!(human(5), "5s");
        assert_eq!(human(300), "5m");
        assert_eq!(human(7200), "2h");
        assert_eq!(human(86_400 * 3), "3d");
        let now = Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap();
        assert_eq!(ago(now, None), "never");
        assert_eq!(ago(now, Some(now - Duration::minutes(3))), "3m ago");
        assert_eq!(until(now, Some(now + Duration::hours(2))), "in 2h");
        assert_eq!(until(now, Some(now - Duration::seconds(1))), "overdue");
    }
}
