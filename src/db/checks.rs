//! Check configuration persistence: the `checks` and `check_channels` tables.
//!
//! It writes configuration (create, update, delete) and loads every check at
//! startup. The runtime columns (status, last ping, ...) are written only by
//! the writer; `load_all` reads them back so the registry starts where it
//! stopped. A row that cannot be decoded is returned in `unreadable` instead of
//! failing the whole load.
//!
//! Rust concepts shown here:
//! - A private `Row` struct filled by `query_as!`, converted into the domain
//!   `Check` by a fallible method (`into_check`, with `?` on every parse).
//! - A `match` over the `Schedule` enum to map each variant to its columns.
//! - Transactions: replacing a check's channel links is delete-then-insert in
//!   one `begin()`/`commit()`, so readers never see half of it.

use chrono::Duration;
use std::collections::HashMap;

use super::{DbError, DbResult, SqlitePool, opt_ts, parse_enum, parse_ts, parse_uuid, ts};
use crate::domain::model::{ChannelId, Check, CheckId, Schedule};
use crate::domain::schedule::{MAX_SECS, compile_cron};

/// Columns derived from a `Schedule`: (kind, period_secs, cron_expr, timezone).
fn schedule_columns(s: &Schedule) -> (&'static str, Option<i64>, Option<String>, String) {
    match s {
        Schedule::Period { period } => ("period", Some(period.num_seconds()), None, "UTC".into()),
        Schedule::Cron { expr, tz, .. } => {
            ("cron", None, Some(expr.clone()), tz.name().to_string())
        }
    }
}

fn schedule_from(
    kind: &str,
    period: Option<i64>,
    cron: Option<String>,
    tz: &str,
) -> DbResult<Schedule> {
    match (kind, period, cron) {
        ("period", Some(p), _) => Ok(Schedule::Period {
            period: stored_secs("period_secs", p, 1)?,
        }),
        ("cron", _, Some(expr)) => {
            // Syntax and timezone only: a stored schedule that cannot fire
            // is handled by `deadline`'s fallback, not by refusing to load.
            compile_cron(&expr, tz).map_err(|e| DbError::Corrupt(e.to_string()))
        }
        _ => Err(DbError::Corrupt(format!("schedule kind {kind}"))),
    }
}

/// A stored number of seconds as a `Duration`, if it lies in `min..=MAX_SECS`.
///
/// The API never stores anything else, but a row edited by hand could:
/// `Duration::seconds` panics past about ±292 billion years, and the
/// scheduler's `last_ping + period` would overflow long before that. Such a
/// row becomes unreadable instead of panicking the startup load.
fn stored_secs(column: &str, secs: i64, min: i64) -> DbResult<Duration> {
    if !(min..=MAX_SECS).contains(&secs) {
        return Err(DbError::Corrupt(format!(
            "{column} {secs} is outside {min}..={MAX_SECS}"
        )));
    }
    Duration::try_seconds(secs).ok_or_else(|| DbError::Corrupt(format!("{column} {secs}")))
}

fn tags_to_text(tags: &[String]) -> String {
    tags.join(" ")
}

fn tags_from_text(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

async fn replace_channel_links(
    tx: &mut sqlx::SqliteConnection,
    check_id: &str,
    channels: &[ChannelId],
) -> DbResult<()> {
    sqlx::query!("DELETE FROM check_channels WHERE check_id = ?", check_id)
        .execute(&mut *tx)
        .await?;
    for ch in channels {
        let ch = ch.to_string();
        sqlx::query!(
            "INSERT INTO check_channels (check_id, channel_id) VALUES (?, ?)",
            check_id,
            ch
        )
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Insert a new check (configuration and initial runtime state).
pub async fn insert(pool: &SqlitePool, c: &Check) -> DbResult<()> {
    let id = c.id.to_string();
    let ping_key = c.ping_key.to_string();
    let (kind, period, cron, tz) = schedule_columns(&c.schedule);
    let tags = tags_to_text(&c.tags);
    let grace = c.grace.num_seconds();
    let status = c.status.as_str();
    let last_ping = c.last_ping_at.map(ts);
    let last_start = c.last_start_at.map(ts);
    let created = ts(c.created_at);
    let updated = ts(c.updated_at);
    let mut tx = pool.begin().await?;
    sqlx::query!(
        r#"INSERT INTO checks (id, ping_key, name, description, tags, schedule_kind, period_secs, cron_expr,
             timezone, grace_secs, status, last_ping_at, last_start_at, last_start_rid,
             last_duration_ms, n_pings, created_at, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        id,
        ping_key,
        c.name,
        c.description,
        tags,
        kind,
        period,
        cron,
        tz,
        grace,
        status,
        last_ping,
        last_start,
        c.last_start_rid,
        c.last_duration_ms,
        c.n_pings,
        created,
        updated
    )
    .execute(&mut *tx)
    .await?;
    replace_channel_links(&mut tx, &id, &c.channel_ids).await?;
    tx.commit().await?;
    Ok(())
}

/// Update configuration columns and channel links only.
pub async fn update_config(pool: &SqlitePool, c: &Check) -> DbResult<bool> {
    let id = c.id.to_string();
    let (kind, period, cron, tz) = schedule_columns(&c.schedule);
    let tags = tags_to_text(&c.tags);
    let grace = c.grace.num_seconds();
    let updated = ts(c.updated_at);
    let mut tx = pool.begin().await?;
    let n = sqlx::query!(
        r#"UPDATE checks SET name = ?, description = ?, tags = ?, schedule_kind = ?, period_secs = ?,
             cron_expr = ?, timezone = ?, grace_secs = ?, updated_at = ?
           WHERE id = ?"#,
        c.name,
        c.description,
        tags,
        kind,
        period,
        cron,
        tz,
        grace,
        updated,
        id
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 0 {
        return Ok(false);
    }
    replace_channel_links(&mut tx, &id, &c.channel_ids).await?;
    tx.commit().await?;
    Ok(true)
}

pub async fn delete(pool: &SqlitePool, id: CheckId) -> DbResult<bool> {
    let id = id.to_string();
    let n = sqlx::query!("DELETE FROM checks WHERE id = ?", id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n > 0)
}

struct Row {
    id: String,
    ping_key: String,
    name: String,
    description: String,
    tags: String,
    schedule_kind: String,
    period_secs: Option<i64>,
    cron_expr: Option<String>,
    timezone: String,
    grace_secs: i64,
    status: String,
    last_ping_at: Option<String>,
    last_start_at: Option<String>,
    last_start_rid: Option<String>,
    last_duration_ms: Option<i64>,
    n_pings: i64,
    created_at: String,
    updated_at: String,
}

impl Row {
    fn into_check(self, channel_ids: Vec<ChannelId>) -> DbResult<Check> {
        Ok(Check {
            id: parse_uuid(&self.id)?,
            ping_key: parse_uuid(&self.ping_key)?,
            name: self.name,
            description: self.description,
            tags: tags_from_text(&self.tags),
            schedule: schedule_from(
                &self.schedule_kind,
                self.period_secs,
                self.cron_expr,
                &self.timezone,
            )?,
            // 0 is below the API's minimum but harmless, and tests use it.
            grace: stored_secs("grace_secs", self.grace_secs, 0)?,
            status: parse_enum(&self.status)?,
            last_ping_at: opt_ts(self.last_ping_at)?,
            last_start_at: opt_ts(self.last_start_at)?,
            last_start_rid: self.last_start_rid,
            last_duration_ms: self.last_duration_ms,
            n_pings: self.n_pings,
            flip_mark: 0,
            channel_ids,
            created_at: parse_ts(&self.created_at)?,
            updated_at: parse_ts(&self.updated_at)?,
        })
    }
}

/// What `load_all` found: the checks that decoded, and the rows that did not.
#[derive(Debug)]
pub struct LoadedChecks {
    pub checks: Vec<Check>,
    /// `(id, why)` for each row that could not be decoded. The id is the raw
    /// column text, because a corrupt row may not even hold a valid UUID.
    pub unreadable: Vec<(String, DbError)>,
}

/// Every readable check with its channel links (used at startup).
///
/// One corrupt row must not stop the whole service from starting, so rows that
/// fail to decode are returned in `unreadable` instead of failing the load.
pub async fn load_all(pool: &SqlitePool) -> DbResult<LoadedChecks> {
    let mut links: HashMap<String, Vec<ChannelId>> = HashMap::new();
    for l in sqlx::query!("SELECT check_id, channel_id FROM check_channels ORDER BY channel_id")
        .fetch_all(pool)
        .await?
    {
        // One bad link loses that link, not the whole startup.
        match parse_uuid(&l.channel_id) {
            Ok(ch) => links.entry(l.check_id).or_default().push(ch),
            Err(e) => tracing::warn!(
                check = %l.check_id,
                channel = %l.channel_id,
                error = %e,
                "skipping an unreadable check-channel link"
            ),
        }
    }
    let rows = sqlx::query_as!(Row, "SELECT id, ping_key, name, description, tags, schedule_kind, period_secs, cron_expr, timezone, grace_secs, status, last_ping_at, last_start_at, last_start_rid, last_duration_ms, n_pings, created_at, updated_at FROM checks")
        .fetch_all(pool)
        .await?;
    let mut loaded = LoadedChecks {
        checks: Vec::with_capacity(rows.len()),
        unreadable: Vec::new(),
    };
    for r in rows {
        let id = r.id.clone();
        let ch = links.remove(&id).unwrap_or_default();
        match r.into_check(ch) {
            Ok(c) => loaded.checks.push(c),
            Err(e) => loaded.unreadable.push((id, e)),
        }
    }
    Ok(loaded)
}

pub async fn get(pool: &SqlitePool, id: CheckId) -> DbResult<Option<Check>> {
    let id = id.to_string();
    let Some(row) = sqlx::query_as!(Row, "SELECT id, ping_key, name, description, tags, schedule_kind, period_secs, cron_expr, timezone, grace_secs, status, last_ping_at, last_start_at, last_start_rid, last_duration_ms, n_pings, created_at, updated_at FROM checks WHERE id = ?", id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(None);
    };
    let channels = sqlx::query_scalar!(
        "SELECT channel_id FROM check_channels WHERE check_id = ? ORDER BY channel_id",
        id
    )
    .fetch_all(pool)
    .await?
    .iter()
    .map(|s| parse_uuid(s))
    .collect::<DbResult<Vec<_>>>()?;
    row.into_check(channels).map(Some)
}
