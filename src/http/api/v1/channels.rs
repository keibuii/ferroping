//! Notification channels over REST: the v1 JSON shapes, their conversions into
//! the service inputs, and the handlers. The operations themselves live in
//! `service::channels`, shared with the dashboard.
//!
//! A channel's secret (Telegram bot token, Slack/Discord webhook URL, a
//! webhook's query and password) is shown hidden (see `notify::secrets`).
//! Sending that form back in an update, or leaving the field out, keeps the
//! stored secret.
//!
//! Rust concepts shown here: `From` impls between a serde request shape and a
//! plain service input, so the service never depends on JSON details.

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
use crate::domain::model::ChannelId;
use crate::http::error::ApiError;
use crate::notify::redact_config;
use crate::service::channels::{
    ChannelChanges, NewChannel, create_channel, delete_channel, test_channel, update_channel,
};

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
            config: redact_config(c.kind, &c.config),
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

impl From<CreateChannel> for NewChannel {
    fn from(c: CreateChannel) -> Self {
        NewChannel {
            name: c.name,
            kind: c.kind,
            config: c.config,
        }
    }
}

impl From<UpdateChannel> for ChannelChanges {
    fn from(u: UpdateChannel) -> Self {
        ChannelChanges {
            name: u.name,
            config: u.config,
        }
    }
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
    let row = create_channel(&state, input.into()).await?;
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
    let row = update_channel(&state, parse_id(&id)?, input.into()).await?;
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
