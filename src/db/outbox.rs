//! The notification outbox: one row per (state change × channel) to notify.
//! Rows are written by the writer in the same transaction as the flip, so a
//! notification can never be lost between "status changed" and "message sent".

use chrono::{DateTime, Utc};

use super::channels::{ChannelRow, row_to_channel};
use super::{DbResult, SqlitePool, opt_ts, parse_enum, parse_ts, parse_uuid, ts};
use crate::model::Flip;

/// A notification waiting to be sent, joined with everything needed to send it.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxItem {
    pub id: i64,
    pub attempts: i64,
    pub flip: Flip,
    pub check_name: String,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub channel: ChannelRow,
}

/// Pending rows whose `next_attempt_at <= now`, oldest first.
pub async fn due(pool: &SqlitePool, now: DateTime<Utc>, limit: u32) -> DbResult<Vec<OutboxItem>> {
    let now = ts(now);
    let limit = i64::from(limit);
    sqlx::query!(
        r#"SELECT o.id AS "id!", o.attempts, f.check_id, f.from_status, f.to_status, f.at, f.reason,
                  c.name AS check_name, c.last_ping_at,
                  ch.id AS channel_id, ch.name AS channel_name, ch.kind, ch.config, ch.created_at AS channel_created_at
           FROM outbox o
           JOIN flips f ON f.id = o.flip_id
           JOIN checks c ON c.id = f.check_id
           JOIN channels ch ON ch.id = o.channel_id
           WHERE o.state = 'pending' AND o.next_attempt_at <= ?
           ORDER BY o.next_attempt_at, o.id
           LIMIT ?"#,
        now,
        limit
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        Ok(OutboxItem {
            id: r.id,
            attempts: r.attempts,
            flip: Flip {
                check_id: parse_uuid(&r.check_id)?,
                from: parse_enum(&r.from_status)?,
                to: parse_enum(&r.to_status)?,
                at: parse_ts(&r.at)?,
                reason: r.reason,
            },
            check_name: r.check_name,
            last_ping_at: opt_ts(r.last_ping_at)?,
            channel: row_to_channel(&r.channel_id, r.channel_name, &r.kind, &r.config, &r.channel_created_at)?,
        })
    })
    .collect()
}

pub async fn mark_sent(pool: &SqlitePool, id: i64, now: DateTime<Utc>) -> DbResult<()> {
    let now = ts(now);
    sqlx::query!(
        "UPDATE outbox SET state = 'sent', attempts = attempts + 1, last_error = NULL, updated_at = ? WHERE id = ?",
        now,
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_retry(
    pool: &SqlitePool,
    id: i64,
    attempts: i64,
    next_at: DateTime<Utc>,
    err: &str,
    now: DateTime<Utc>,
) -> DbResult<()> {
    let next_at = ts(next_at);
    let now = ts(now);
    sqlx::query!(
        "UPDATE outbox SET attempts = ?, next_attempt_at = ?, last_error = ?, updated_at = ? WHERE id = ?",
        attempts,
        next_at,
        err,
        now,
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn mark_failed(
    pool: &SqlitePool,
    id: i64,
    attempts: i64,
    err: &str,
    now: DateTime<Utc>,
) -> DbResult<()> {
    let now = ts(now);
    sqlx::query!(
        "UPDATE outbox SET state = 'failed', attempts = ?, last_error = ?, updated_at = ? WHERE id = ?",
        attempts,
        err,
        now,
        id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// When the next pending row becomes due, if any.
pub async fn next_due_at(pool: &SqlitePool) -> DbResult<Option<DateTime<Utc>>> {
    let s = sqlx::query_scalar!(
        r#"SELECT MIN(next_attempt_at) AS "t?: String" FROM outbox WHERE state = 'pending'"#
    )
    .fetch_one(pool)
    .await?;
    opt_ts(s)
}

pub async fn pending_count(pool: &SqlitePool) -> DbResult<i64> {
    Ok(
        sqlx::query_scalar!(r#"SELECT COUNT(*) AS "n!: i64" FROM outbox WHERE state = 'pending'"#)
            .fetch_one(pool)
            .await?,
    )
}
