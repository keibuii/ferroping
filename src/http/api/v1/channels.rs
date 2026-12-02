//! Notification channel management (API + service functions).

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::app::AppState;
use crate::db;
use crate::db::channels::{ChannelKind, ChannelRow};
use crate::http::error::ApiError;
use crate::model::ChannelId;
use crate::notify::{build_notifier, send_test};

#[derive(Debug, Serialize)]
pub struct ChannelView {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    pub config: serde_json::Value,
}

impl From<&ChannelRow> for ChannelView {
    fn from(c: &ChannelRow) -> Self {
        ChannelView {
            id: c.id,
            name: c.name.clone(),
            kind: c.kind,
            config: c.config.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateChannel {
    pub name: String,
    pub kind: ChannelKind,
    pub config: serde_json::Value,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateChannel {
    pub name: Option<String>,
    pub config: Option<serde_json::Value>,
}

fn validate_name(name: &str) -> Result<String, ApiError> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 100 {
        return Err(ApiError::InvalidInput(
            "name must be 1..=100 characters".into(),
        ));
    }
    Ok(n.to_string())
}

pub async fn create_channel(
    state: &AppState,
    input: CreateChannel,
) -> Result<ChannelRow, ApiError> {
    let _config = state.config_lock.lock().await;
    build_notifier(input.kind, &input.config, state.cfg.target_policy())?;
    let row = ChannelRow {
        id: Uuid::new_v4(),
        name: validate_name(&input.name)?,
        kind: input.kind,
        config: input.config,
        created_at: state.clock.now(),
    };
    db::channels::insert(&state.pool, &row).await?;
    Ok(row)
}

pub async fn update_channel(
    state: &AppState,
    id: ChannelId,
    input: UpdateChannel,
) -> Result<ChannelRow, ApiError> {
    let _config = state.config_lock.lock().await;
    let mut row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    if let Some(n) = input.name {
        row.name = validate_name(&n)?;
    }
    if let Some(c) = input.config {
        build_notifier(row.kind, &c, state.cfg.target_policy())?;
        row.config = c;
    }
    db::channels::update(&state.pool, &row).await?;
    Ok(row)
}

pub async fn delete_channel(state: &AppState, id: ChannelId) -> Result<(), ApiError> {
    // Also keeps a check update from linking this channel between the
    // database delete and the in-memory cleanup below.
    let _config = state.config_lock.lock().await;
    if !db::channels::delete(&state.pool, id).await? {
        return Err(ApiError::NotFound);
    }
    // The database cascade removed the links; mirror that in memory.
    for check in state.registry.list() {
        if check.channel_ids.contains(&id) {
            state
                .registry
                .update_config(&check.id, |c| c.channel_ids.retain(|x| *x != id));
        }
    }
    Ok(())
}

pub async fn test_channel(state: &AppState, id: ChannelId) -> Result<(), ApiError> {
    let row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ApiError::NotFound)?;
    send_test(
        &state.http,
        row.kind,
        &row.config,
        &row.name,
        state.cfg.target_policy(),
        state.clock.now(),
    )
    .await?;
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/channels", get(list).post(create))
        .route("/channels/{id}", get(read).patch(update).delete(remove))
        .route("/channels/{id}/test", post(test))
}

fn parse_id(s: &str) -> Result<Uuid, ApiError> {
    s.parse().map_err(|_| ApiError::NotFound)
}

async fn list(State(state): State<AppState>) -> Result<Json<Vec<ChannelView>>, ApiError> {
    let rows = db::channels::list(&state.pool).await?;
    Ok(Json(rows.iter().map(ChannelView::from).collect()))
}

async fn create(
    State(state): State<AppState>,
    body: Result<Json<CreateChannel>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = body?;
    let row = create_channel(&state, input).await?;
    Ok((StatusCode::CREATED, Json(ChannelView::from(&row))))
}

async fn read(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ChannelView>, ApiError> {
    let row = db::channels::get(&state.pool, parse_id(&id)?)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(ChannelView::from(&row)))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<UpdateChannel>, JsonRejection>,
) -> Result<Json<ChannelView>, ApiError> {
    let Json(input) = body?;
    let row = update_channel(&state, parse_id(&id)?, input).await?;
    Ok(Json(ChannelView::from(&row)))
}

async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    delete_channel(&state, parse_id(&id)?).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    test_channel(&state, parse_id(&id)?).await?;
    Ok(Json(json!({ "ok": true })))
}
