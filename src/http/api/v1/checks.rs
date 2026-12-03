//! Check management over REST: the v1 JSON shapes, their conversions into the
//! service inputs, and the handlers. The operations themselves live in
//! `service::checks`, shared with the dashboard.
//!
//! A check has two UUIDs. `id` is public: the server picks it, and it names the
//! check in URLs and alerts. `ping_key` is the secret in the ping URL; a client
//! may choose it (to keep a Healthchecks ping URL working) but never the id.
//!
//! Rust concepts shown here: serde derives with `deny_unknown_fields` (a typo,
//! or a forbidden field such as `id`, is a 400 rather than silently ignored),
//! `From` impls that turn a JSON shape into a service input (so the service
//! never sees serde types), and taking an extractor as
//! `Result<Query<T>, QueryRejection>` to shape its error.

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::app::AppState;
use crate::db;
use crate::domain::model::{ChannelId, Check, CheckId, Flip, PingKey, Schedule, Status};
use crate::domain::schedule;
use crate::domain::state::{ListFilter, PingRecord};
use crate::http::error::ApiError;
use crate::service::checks::{
    CheckChanges, NewCheck, ScheduleInput, create_check, delete_check, list_page, pause_check,
    update_check,
};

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

impl From<ScheduleView> for ScheduleInput {
    fn from(v: ScheduleView) -> Self {
        match v {
            ScheduleView::Period { period_secs } => ScheduleInput::Period { period_secs },
            ScheduleView::Cron { cron, tz } => ScheduleInput::Cron { cron, tz },
        }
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

// Infallible on purpose: every check of the values happens inside the
// service, in the order it always has (a taken ping key is reported before a
// bad schedule), so the first error a client sees does not depend on where a
// rule is written.
impl From<CreateCheck> for NewCheck {
    fn from(c: CreateCheck) -> Self {
        NewCheck {
            ping_key: c.ping_key,
            name: c.name,
            description: c.description,
            tags: c.tags,
            schedule: c.schedule.map(ScheduleInput::from),
            grace_secs: c.grace_secs,
            channels: c.channels,
        }
    }
}

impl From<UpdateCheck> for CheckChanges {
    fn from(u: UpdateCheck) -> Self {
        CheckChanges {
            name: u.name,
            description: u.description,
            tags: u.tags,
            schedule: u.schedule.map(ScheduleInput::from),
            grace_secs: u.grace_secs,
            channels: u.channels,
        }
    }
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
    let check = create_check(&state, input.into()).await?;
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
    let check = update_check(&state, parse_id(&id)?, input.into()).await?;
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
    query: Result<Query<Limit>, QueryRejection>,
) -> Result<Json<Vec<PingView>>, ApiError> {
    let Query(q) = query.map_err(|e| ApiError::InvalidInput(e.body_text()))?;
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
    query: Result<Query<Limit>, QueryRejection>,
) -> Result<Json<Vec<FlipView>>, ApiError> {
    let Query(q) = query.map_err(|e| ApiError::InvalidInput(e.body_text()))?;
    let id = parse_id(&id)?;
    if !state.registry.contains(&id) {
        return Err(ApiError::NotFound);
    }
    let limit = q.limit.unwrap_or(50).clamp(1, MAX_LIST);
    let rows = db::pings::list_flips(&state.pool, id, limit).await?;
    Ok(Json(rows.into_iter().map(FlipView::from).collect()))
}
