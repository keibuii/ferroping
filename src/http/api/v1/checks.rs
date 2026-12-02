//! Check management: JSON shapes, service functions (shared with the dashboard)
//! and REST handlers.
//!
//! A check has two UUIDs. `id` is public: the server picks it, and it names the
//! check in URLs and alerts. `ping_key` is the secret in the ping URL; a client
//! may choose it (to keep a Healthchecks ping URL working) but never the id.
//!
//! Listings are paged: `list_page` returns one page in (lowercase name, id)
//! order plus an opaque cursor for the next one, so neither the API nor the
//! dashboard ever copies every check.
//!
//! Rust concepts shown here: serde derives with `deny_unknown_fields` (a typo,
//! or a forbidden field such as `id`, is a 400 rather than silently ignored),
//! `Result`-returning service functions shared by two front ends, and taking
//! an extractor as `Result<Query<T>, QueryRejection>` to shape its error.

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app::AppState;
use crate::db;
use crate::http::error::ApiError;
use crate::model::{ChannelId, Check, CheckId, Flip, PingKey, Schedule, Status};
use crate::schedule::{self, parse_cron, validate_grace, validate_period};
use crate::state::{ListFilter, ListKey, PingRecord};
use crate::writer::WriteEvent;

pub const DEFAULT_PERIOD_SECS: i64 = 86_400;
pub const DEFAULT_GRACE_SECS: i64 = 3_600;
const MAX_NAME: usize = 100;
const MAX_LIST: u32 = 100;
/// Checks per page of `GET /checks` when `limit` is absent, and its cap.
pub const DEFAULT_PAGE: usize = 100;
pub const MAX_PAGE: usize = 500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum ScheduleView {
    Period { period_secs: i64 },
    Cron { cron: String, tz: String },
}

impl From<&Schedule> for ScheduleView {
    fn from(s: &Schedule) -> Self {
        match s {
            Schedule::Period { period } => ScheduleView::Period {
                period_secs: period.num_seconds(),
            },
            Schedule::Cron { expr, tz, .. } => ScheduleView::Cron {
                cron: expr.clone(),
                tz: tz.name().to_string(),
            },
        }
    }
}

impl ScheduleView {
    /// Validate and build a `Schedule`. `now` is the app clock, so a cron
    /// that never fires is rejected relative to the same time the app uses.
    pub fn into_schedule(self, now: DateTime<Utc>) -> Result<Schedule, ApiError> {
        Ok(match self {
            ScheduleView::Period { period_secs } => {
                validate_period(period_secs)?;
                schedule::period_secs(period_secs)
            }
            ScheduleView::Cron { cron, tz } => parse_cron(&cron, &tz, now)?,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct CheckView {
    pub id: CheckId,
    pub ping_key: PingKey,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub schedule: ScheduleView,
    pub grace_secs: i64,
    pub status: Status,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub last_start_at: Option<DateTime<Utc>>,
    pub last_duration_ms: Option<i64>,
    pub n_pings: i64,
    pub ping_url: String,
    pub channels: Vec<ChannelId>,
    pub next_deadline: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CheckView {
    pub fn new(c: &Check, base_url: &str) -> CheckView {
        CheckView {
            id: c.id,
            ping_key: c.ping_key,
            name: c.name.clone(),
            description: c.description.clone(),
            tags: c.tags.clone(),
            schedule: ScheduleView::from(&c.schedule),
            grace_secs: c.grace.num_seconds(),
            status: c.status,
            last_ping_at: c.last_ping_at,
            last_start_at: c.last_start_at,
            last_duration_ms: c.last_duration_ms,
            n_pings: c.n_pings,
            ping_url: format!("{base_url}/ping/{}", c.ping_key),
            channels: c.channel_ids.clone(),
            next_deadline: schedule::deadline(c),
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCheck {
    /// Keep an existing ping URL (e.g. migrating from Healthchecks); a new
    /// random key when absent. There is no `id` field: the server picks it.
    pub ping_key: Option<PingKey>,
    pub name: String,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub schedule: Option<ScheduleView>,
    pub grace_secs: Option<i64>,
    pub channels: Option<Vec<ChannelId>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCheck {
    pub name: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub schedule: Option<ScheduleView>,
    pub grace_secs: Option<i64>,
    pub channels: Option<Vec<ChannelId>>,
}

#[derive(Debug, Serialize)]
pub struct PingView {
    pub kind: &'static str,
    pub exit_code: Option<u8>,
    pub rid: Option<String>,
    pub at: DateTime<Utc>,
    pub method: String,
    pub remote_addr: Option<String>,
    pub user_agent: Option<String>,
    pub body: String,
    pub duration_ms: Option<i64>,
}

impl From<PingRecord> for PingView {
    fn from(p: PingRecord) -> Self {
        PingView {
            kind: p.kind.as_str(),
            exit_code: p.kind.exit_code(),
            rid: p.rid,
            at: p.at,
            method: p.method,
            remote_addr: p.remote_addr,
            user_agent: p.user_agent,
            body: p.body,
            duration_ms: p.duration_ms,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct FlipView {
    pub from: Status,
    pub to: Status,
    pub at: DateTime<Utc>,
    pub reason: String,
}

impl From<Flip> for FlipView {
    fn from(f: Flip) -> Self {
        FlipView {
            from: f.from,
            to: f.to,
            at: f.at,
            reason: f.reason,
        }
    }
}

fn validate_name(name: &str) -> Result<String, ApiError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return Err(ApiError::InvalidInput(format!(
            "name must be 1..={MAX_NAME} characters"
        )));
    }
    Ok(name.to_string())
}

fn clean_tags(tags: Vec<String>) -> Vec<String> {
    tags.iter()
        .flat_map(|t| t.split_whitespace())
        .map(str::to_string)
        .collect()
}

async fn validate_channels(
    state: &AppState,
    ids: &[ChannelId],
) -> Result<Vec<ChannelId>, ApiError> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if db::channels::get(&state.pool, *id).await?.is_none() {
            return Err(ApiError::InvalidInput(format!("unknown channel {id}")));
        }
        if !out.contains(id) {
            out.push(*id);
        }
    }
    out.sort();
    Ok(out)
}

fn grace(secs: i64) -> Result<Duration, ApiError> {
    validate_grace(secs)?;
    Ok(Duration::seconds(secs))
}

/// Create a check (used by the API and the dashboard).
pub async fn create_check(state: &AppState, input: CreateCheck) -> Result<Check, ApiError> {
    // Held until the registry insert, so two creates with the same key cannot
    // both pass the check below.
    let _config = state.config_lock.lock().await;
    // A fresh v4 UUID per check: 122 random bits, so it never repeats an id
    // that was used (and deleted) before.
    let id = Uuid::new_v4();
    let ping_key = input.ping_key.unwrap_or_else(Uuid::new_v4);
    if state.registry.id_for_ping_key(&ping_key).is_some() {
        return Err(ping_key_taken());
    }
    let schedule = match input.schedule {
        Some(v) => v.into_schedule(state.clock.now())?,
        None => schedule::period_secs(DEFAULT_PERIOD_SECS),
    };
    let mut check = Check::new(
        id,
        ping_key,
        validate_name(&input.name)?,
        schedule,
        grace(input.grace_secs.unwrap_or(DEFAULT_GRACE_SECS))?,
        state.clock.now(),
    );
    check.description = input.description.unwrap_or_default();
    check.tags = clean_tags(input.tags.unwrap_or_default());
    check.channel_ids = validate_channels(state, &input.channels.unwrap_or_default()).await?;
    // Backstop: the UNIQUE constraint catches a key the registry missed.
    db::checks::insert(&state.pool, &check).await.map_err(|e| {
        if e.is_unique_violation() {
            ping_key_taken()
        } else {
            e.into()
        }
    })?;
    state.registry.insert(check.clone());
    Ok(check)
}

/// The key itself is a secret, so the message does not repeat it.
fn ping_key_taken() -> ApiError {
    ApiError::Conflict("a check with this ping_key already exists".into())
}

/// Update configuration fields; runtime state is untouched.
pub async fn update_check(
    state: &AppState,
    id: CheckId,
    input: UpdateCheck,
) -> Result<Check, ApiError> {
    // Held from the read to the registry update, so a concurrent change can
    // neither be overwritten with stale fields nor land in only one of the
    // database and memory.
    let _config = state.config_lock.lock().await;
    let mut check = state.registry.get(&id).ok_or(ApiError::NotFound)?;
    if let Some(n) = input.name {
        check.name = validate_name(&n)?;
    }
    if let Some(d) = input.description {
        check.description = d;
    }
    if let Some(t) = input.tags {
        check.tags = clean_tags(t);
    }
    if let Some(s) = input.schedule {
        check.schedule = s.into_schedule(state.clock.now())?;
    }
    if let Some(g) = input.grace_secs {
        check.grace = grace(g)?;
    }
    if let Some(ch) = input.channels {
        check.channel_ids = validate_channels(state, &ch).await?;
    }
    check.updated_at = state.clock.now();
    if !db::checks::update_config(&state.pool, &check).await? {
        return Err(ApiError::NotFound);
    }
    let updated = state
        .registry
        .update_config(&id, |c| {
            c.name = check.name.clone();
            c.description = check.description.clone();
            c.tags = check.tags.clone();
            c.schedule = check.schedule.clone();
            c.grace = check.grace;
            c.channel_ids = check.channel_ids.clone();
            c.updated_at = check.updated_at;
        })
        .ok_or(ApiError::NotFound)?;
    if let Some(d) = schedule::deadline(&updated) {
        state.scheduler.schedule(id, d);
    }
    Ok(updated)
}

pub async fn delete_check(state: &AppState, id: CheckId) -> Result<(), ApiError> {
    let _config = state.config_lock.lock().await;
    let existed = db::checks::delete(&state.pool, id).await?;
    let in_memory = state.registry.remove(&id).is_some();
    if existed || in_memory {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}

/// The opaque cursor for "after this row": base64url of `name\0id`, where
/// `name` is lowercased (the sort key). Clients must not build it themselves.
pub fn encode_cursor(key: &ListKey) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}\0{}", key.0, key.1))
}

pub fn decode_cursor(s: &str) -> Result<ListKey, ApiError> {
    let bad = || ApiError::InvalidInput("invalid cursor".into());
    let bytes = URL_SAFE_NO_PAD.decode(s).map_err(|_| bad())?;
    let text = String::from_utf8(bytes).map_err(|_| bad())?;
    // The id never contains NUL, so the last one is the separator even if a
    // name somehow does.
    let (name, id) = text.rsplit_once('\0').ok_or_else(bad)?;
    Ok((name.to_string(), id.parse().map_err(|_| bad())?))
}

/// One page of checks after the cursor `after`, and the cursor of the next
/// page (`None` on the last one). One extra row is asked for, so a page that
/// ends exactly at the last check already says there is no next page.
pub fn list_page(
    state: &AppState,
    filter: &ListFilter,
    after: Option<&str>,
    limit: usize,
) -> Result<(Vec<Check>, Option<String>), ApiError> {
    let after = after.map(decode_cursor).transpose()?;
    let mut page = state.registry.page(filter, after, limit + 1);
    // The cursor is the key the last row was selected by, not one rebuilt
    // from its copy: the check may have been renamed in between.
    let next = if page.len() > limit {
        page.truncate(limit);
        page.last().map(|(key, _)| encode_cursor(key))
    } else {
        None
    };
    Ok((page.into_iter().map(|(_, c)| c).collect(), next))
}

/// How long pausing waits for a slot in the writer queue before giving up.
const PAUSE_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Pause a check. A writer slot is reserved first and the flip is queued
/// while the check is locked (see `Registry::pause_then`), so memory never
/// changes without its database write queued in the right order.
pub async fn pause_check(state: &AppState, id: CheckId) -> Result<Check, ApiError> {
    let permit = match tokio::time::timeout(PAUSE_SLOT_WAIT, state.writer_tx.reserve()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(anyhow::anyhow!("writer stopped").into()),
        Err(_) => return Err(ApiError::Busy),
    };
    state
        .registry
        .pause_then(&id, state.clock.now(), |flip, snapshot| {
            permit.send(WriteEvent::Flip { flip, snapshot });
        });
    state.registry.get(&id).ok_or(ApiError::NotFound)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/checks", get(list).post(create))
        .route("/checks/{id}", get(read).patch(update).delete(remove))
        .route("/checks/{id}/pause", post(pause))
        .route("/checks/{id}/pings", get(pings))
        .route("/checks/{id}/flips", get(flips))
}

fn parse_id(s: &str) -> Result<Uuid, ApiError> {
    s.parse().map_err(|_| ApiError::NotFound)
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    limit: Option<u32>,
    after: Option<String>,
    status: Option<String>,
    tag: Option<String>,
}

#[derive(Debug, Serialize)]
struct CheckPage {
    checks: Vec<CheckView>,
    /// The `after` value for the next page; `null` on the last page.
    next: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<CheckPage>, ApiError> {
    let Query(q) = query.map_err(|e| ApiError::InvalidInput(e.body_text()))?;
    let status = q
        .status
        .map(|s| s.parse::<Status>())
        .transpose()
        .map_err(|e| ApiError::InvalidInput(format!("status: {e}")))?;
    let filter = ListFilter {
        status,
        tag: q.tag,
        q: None,
    };
    let limit = q
        .limit
        .map_or(DEFAULT_PAGE, |n| n as usize)
        .clamp(1, MAX_PAGE);
    let (checks, next) = list_page(&state, &filter, q.after.as_deref(), limit)?;
    Ok(Json(CheckPage {
        checks: checks
            .iter()
            .map(|c| CheckView::new(c, state.cfg.base()))
            .collect(),
        next,
    }))
}

async fn create(
    State(state): State<AppState>,
    body: Result<Json<CreateCheck>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = body?;
    let check = create_check(&state, input).await?;
    Ok((
        StatusCode::CREATED,
        Json(CheckView::new(&check, state.cfg.base())),
    ))
}

async fn read(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CheckView>, ApiError> {
    let check = state
        .registry
        .get(&parse_id(&id)?)
        .ok_or(ApiError::NotFound)?;
    Ok(Json(CheckView::new(&check, state.cfg.base())))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<UpdateCheck>, JsonRejection>,
) -> Result<Json<CheckView>, ApiError> {
    let Json(input) = body?;
    let check = update_check(&state, parse_id(&id)?, input).await?;
    Ok(Json(CheckView::new(&check, state.cfg.base())))
}

async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    delete_check(&state, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CheckView>, ApiError> {
    let check = pause_check(&state, parse_id(&id)?).await?;
    Ok(Json(CheckView::new(&check, state.cfg.base())))
}

#[derive(Debug, Deserialize)]
struct Limit {
    limit: Option<u32>,
}

async fn pings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<Limit>,
) -> Result<Json<Vec<PingView>>, ApiError> {
    let id = parse_id(&id)?;
    if !state.registry.contains(&id) {
        return Err(ApiError::NotFound);
    }
    let limit = q.limit.unwrap_or(50).clamp(1, MAX_LIST);
    let rows = db::pings::list_for_check(&state.pool, id, limit).await?;
    Ok(Json(rows.into_iter().map(PingView::from).collect()))
}

async fn flips(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<Limit>,
) -> Result<Json<Vec<FlipView>>, ApiError> {
    let id = parse_id(&id)?;
    if !state.registry.contains(&id) {
        return Err(ApiError::NotFound);
    }
    let limit = q.limit.unwrap_or(50).clamp(1, MAX_LIST);
    let rows = db::pings::list_flips(&state.pool, id, limit).await?;
    Ok(Json(rows.into_iter().map(FlipView::from).collect()))
}
