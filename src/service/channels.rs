//! Notification channel operations shared by the REST API and the dashboard:
//! create, update, delete, and send a test message.
//!
//! A channel's config is checked by building its notifier (`build_notifier`)
//! before it is stored, so a channel that could never deliver is refused up
//! front, including targets the SSRF guard blocks.
//!
//! Rust concepts shown here:
//! - Plain input structs (`NewChannel`, `ChannelChanges`) that each front end
//!   fills from its own request shape.
//! - `?` on a `NotifyError`, which `From<NotifyError> for ServiceError` sorts
//!   into "your input is wrong" and "the endpoint refused".

use uuid::Uuid;

use super::ServiceError;
use crate::app::AppState;
use crate::db;
use crate::db::channels::{ChannelKind, ChannelRow};
use crate::domain::model::ChannelId;
use crate::notify::{build_notifier, keep_secrets, send_test};

/// Input for [`create_channel`].
#[derive(Debug)]
pub struct NewChannel {
    pub name: String,
    pub kind: ChannelKind,
    pub config: serde_json::Value,
}

/// Input for [`update_channel`]. `None` leaves a field as it is; the kind
/// cannot change.
#[derive(Debug, Default)]
pub struct ChannelChanges {
    pub name: Option<String>,
    pub config: Option<serde_json::Value>,
}

fn validate_name(name: &str) -> Result<String, ServiceError> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 100 {
        return Err(ServiceError::Invalid(
            "name must be 1..=100 characters".into(),
        ));
    }
    Ok(n.to_string())
}

pub async fn create_channel(
    state: &AppState,
    input: NewChannel,
) -> Result<ChannelRow, ServiceError> {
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
    input: ChannelChanges,
) -> Result<ChannelRow, ServiceError> {
    let _config = state.config_lock.lock().await;
    let mut row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ServiceError::NotFound)?;
    if let Some(n) = input.name {
        row.name = validate_name(&n)?;
    }
    if let Some(c) = input.config {
        let c = keep_secrets(row.kind, &row.config, c);
        build_notifier(row.kind, &c, state.cfg.target_policy())?;
        row.config = c;
    }
    db::channels::update(&state.pool, &row).await?;
    Ok(row)
}

pub async fn delete_channel(state: &AppState, id: ChannelId) -> Result<(), ServiceError> {
    // Also keeps a check update from linking this channel between the
    // database delete and the in-memory cleanup below.
    let _config = state.config_lock.lock().await;
    if !db::channels::delete(&state.pool, id).await? {
        return Err(ServiceError::NotFound);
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

/// Send a test message through a stored channel.
pub async fn test_channel(state: &AppState, id: ChannelId) -> Result<(), ServiceError> {
    let row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ServiceError::NotFound)?;
    send_test(
        &state.http,
        row.kind,
        &row.config,
        &row.name,
        state.cfg.target_policy(),
        state.clock.now(),
        state.cfg.notify_tz(),
    )
    .await?;
    Ok(())
}
