//! Check operations shared by the REST API and the dashboard: create, update,
//! delete, pause, and paged listing.
//!
//! A check has two UUIDs. `id` is public: the server picks it, and it names the
//! check in URLs and alerts. `ping_key` is the secret in the ping URL; a client
//! may choose it (to keep a Healthchecks ping URL working) but never the id.
//! The two sets never overlap: a chosen key equal to any check's `id` or
//! `ping_key` is a conflict, and a generated one is redrawn on a clash.
//!
//! Every change holds `state.config_lock` from its first read to its last
//! write, so the database and the in-memory registry never disagree about a
//! check's configuration. The one exception is `pause_check`: it changes no
//! configuration, only status, and gets its ordering from `Registry::pause_then`
//! (the flip is queued while the check is locked) and the single writer.
//!
//! Listings are paged: `list_page` returns one page in (lowercase name, id)
//! order plus an opaque cursor for the next one, so neither the API nor the
//! dashboard ever copies every check.
//!
//! Rust concepts shown here:
//! - Plain input structs (`NewCheck`, `CheckChanges`) with no serde
//!   attributes: each front end converts its own request shape into them.
//! - `Option<T>` fields for "change only what was given" updates.
//! - `Result<_, ServiceError>` with `?`, where `From` impls turn database and
//!   schedule errors into service errors.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use super::ServiceError;
use crate::app::AppState;
use crate::db;
use crate::domain::model::{ChannelId, Check, CheckId, PingKey, Schedule};
use crate::domain::schedule::{self, parse_cron, validate_grace, validate_period};
use crate::domain::state::{ListFilter, ListKey};
use crate::tasks::writer::WriteEvent;

pub const DEFAULT_PERIOD_SECS: i64 = 86_400;
pub const DEFAULT_GRACE_SECS: i64 = 3_600;
const MAX_NAME: usize = 100;

/// A schedule as the user gave it, not yet validated.
#[derive(Debug, Clone, PartialEq)]
pub enum ScheduleInput {
    Period { period_secs: i64 },
    Cron { cron: String, tz: String },
}

impl ScheduleInput {
    /// Validate and build a `Schedule`. `now` is the app clock, so a cron
    /// that never fires is rejected relative to the same time the app uses.
    pub fn into_schedule(self, now: DateTime<Utc>) -> Result<Schedule, ServiceError> {
        Ok(match self {
            ScheduleInput::Period { period_secs } => {
                validate_period(period_secs)?;
                schedule::period_secs(period_secs)
            }
            ScheduleInput::Cron { cron, tz } => parse_cron(&cron, &tz, now)?,
        })
    }
}

/// Input for [`create_check`]. Absent fields get defaults.
#[derive(Debug, Default)]
pub struct NewCheck {
    /// Keep an existing ping URL; a new random key when absent.
    pub ping_key: Option<PingKey>,
    pub name: String,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub schedule: Option<ScheduleInput>,
    pub grace_secs: Option<i64>,
    pub channels: Option<Vec<ChannelId>>,
}

/// Input for [`update_check`]. `None` leaves a field as it is.
#[derive(Debug, Default)]
pub struct CheckChanges {
    pub name: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub schedule: Option<ScheduleInput>,
    pub grace_secs: Option<i64>,
    pub channels: Option<Vec<ChannelId>>,
}

fn validate_name(name: &str) -> Result<String, ServiceError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return Err(ServiceError::Invalid(format!(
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
) -> Result<Vec<ChannelId>, ServiceError> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if db::channels::get(&state.pool, *id).await?.is_none() {
            return Err(ServiceError::Invalid(format!("unknown channel {id}")));
        }
        if !out.contains(id) {
            out.push(*id);
        }
    }
    out.sort();
    Ok(out)
}

fn grace(secs: i64) -> Result<Duration, ServiceError> {
    validate_grace(secs)?;
    Ok(Duration::seconds(secs))
}

/// Create a check.
pub async fn create_check(state: &AppState, input: NewCheck) -> Result<Check, ServiceError> {
    // Held until the registry insert, so two creates with the same key cannot
    // both pass the check below.
    let _config = state.config_lock.lock().await;
    // The ids and the ping keys are one disjoint set of UUIDs: a public id
    // (fine to log and share) must never also be somebody's secret key. A key
    // chosen by the client is rejected when it equals any check's id or key.
    if let Some(k) = &input.ping_key
        && (state.registry.id_for_ping_key(k).is_some() || state.registry.contains(k))
    {
        return Err(ping_key_taken());
    }
    // A fresh v4 UUID has 122 random bits, so a clash is astronomically
    // unlikely; the loops make it impossible rather than improbable. They are
    // race-free because `config_lock` is held until the registry insert.
    let in_use =
        |u: &Uuid| state.registry.contains(u) || state.registry.id_for_ping_key(u).is_some();
    let id = std::iter::repeat_with(Uuid::new_v4)
        .find(|u| !in_use(u) && input.ping_key.as_ref() != Some(u))
        .expect("repeat_with never ends");
    let ping_key = input.ping_key.unwrap_or_else(|| {
        std::iter::repeat_with(Uuid::new_v4)
            .find(|u| !in_use(u) && *u != id)
            .expect("repeat_with never ends")
    });
    let schedule = match input.schedule {
        Some(s) => s.into_schedule(state.clock.now())?,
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
    // Mapped by hand: any other database error stays internal.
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
fn ping_key_taken() -> ServiceError {
    ServiceError::Conflict("a check with this ping_key or id already exists".into())
}

/// Update configuration fields; runtime state is untouched.
pub async fn update_check(
    state: &AppState,
    id: CheckId,
    input: CheckChanges,
) -> Result<Check, ServiceError> {
    // Held from the read to the registry update, so a concurrent change can
    // neither be overwritten with stale fields nor land in only one of the
    // database and memory.
    let _config = state.config_lock.lock().await;
    let mut check = state.registry.get(&id).ok_or(ServiceError::NotFound)?;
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
        return Err(ServiceError::NotFound);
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
        .ok_or(ServiceError::NotFound)?;
    if let Some(d) = schedule::deadline(&updated) {
        state.scheduler.schedule(id, d);
    }
    Ok(updated)
}

pub async fn delete_check(state: &AppState, id: CheckId) -> Result<(), ServiceError> {
    let _config = state.config_lock.lock().await;
    let existed = db::checks::delete(&state.pool, id).await?;
    let in_memory = state.registry.remove(&id).is_some();
    if existed || in_memory {
        Ok(())
    } else {
        Err(ServiceError::NotFound)
    }
}

/// The opaque cursor for "after this row": base64url of `name\0id`, where
/// `name` is lowercased (the sort key). Clients must not build it themselves.
pub fn encode_cursor(key: &ListKey) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}\0{}", key.0, key.1))
}

pub fn decode_cursor(s: &str) -> Result<ListKey, ServiceError> {
    let bad = || ServiceError::Invalid("invalid cursor".into());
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
) -> Result<(Vec<Check>, Option<String>), ServiceError> {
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
pub async fn pause_check(state: &AppState, id: CheckId) -> Result<Check, ServiceError> {
    let permit = match tokio::time::timeout(PAUSE_SLOT_WAIT, state.writer_tx.reserve()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) => return Err(anyhow::anyhow!("writer stopped").into()),
        Err(_) => return Err(ServiceError::Busy),
    };
    state
        .registry
        .pause_then(&id, state.clock.now(), |flip, snapshot| {
            permit.send(WriteEvent::Flip { flip, snapshot });
        });
    state.registry.get(&id).ok_or(ServiceError::NotFound)
}
