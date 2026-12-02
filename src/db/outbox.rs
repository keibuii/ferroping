//! The notification outbox: one row per (state change × channel) to notify.
//! Rows are written by the writer in the same transaction as the flip, so a
//! notification can never be lost between "status changed" and "message sent".

use chrono::{DateTime, Utc};

use super::channels::{ChannelRow, row_to_channel};
use super::{DbError, DbResult, SqlitePool, opt_ts, parse_enum, parse_ts, parse_uuid, ts};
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

/// A due row that could not be decoded (a corrupt flip, check or channel).
/// Only its id is known for sure, so the caller can still mark it failed.
#[derive(Debug)]
pub struct BadRow {
    pub id: i64,
    pub error: DbError,
}

/// Pending rows whose `next_attempt_at <= now`, oldest first, but only the
/// oldest pending row of each (check, channel) pair, and at most `per_channel`
/// rows of each channel.
///
/// The per-channel cap is a window function (`ROW_NUMBER() OVER (PARTITION
/// BY channel_id …)`: each row's rank within its channel) applied before the
/// `LIMIT`. Capping afterwards, in Rust, let one dead channel with more due
/// rows than `limit` fill the whole window and starve every other channel.
/// The price is that every due row is ranked on each call, not only the first
/// `limit`; the inner query keeps only ids for that, and the joins for the
/// rest run on the rows that are returned.
///
/// The `NOT EXISTS` keeps alerts in order: while an older row for the same
/// check and channel is pending (even one still waiting for its retry), the
/// newer one is not picked, so an Up never overtakes the Down it ends.
///
/// The subquery starts from the check's own flips (`flips_check_id`) and
/// then their outbox rows (`outbox_flip`). `CROSS JOIN` fixes that join
/// order and `INDEXED BY` the index: otherwise SQLite may start from the
/// channel's rows instead, and a channel with many pending rows (an outage
/// that took thousands of checks down) makes every candidate read all of them.
///
/// Each row is decoded on its own: one corrupt row comes back as `Err(BadRow)`
/// and the others stay usable. (Collecting into one `Result` would make a
/// single bad row hide every alert behind it.) The outer `Result` is only for
/// the query itself failing.
pub async fn due(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    per_channel: u32,
    limit: u32,
) -> DbResult<Vec<Result<OutboxItem, BadRow>>> {
    let now = ts(now);
    let per_channel = i64::from(per_channel);
    let limit = i64::from(limit);
    Ok(sqlx::query!(
        r#"SELECT o.id AS "id!", o.attempts, f.check_id, f.from_status, f.to_status, f.at, f.reason,
                  c.name AS check_name, c.last_ping_at,
                  ch.id AS channel_id, ch.name AS channel_name, ch.kind, ch.config, ch.created_at AS channel_created_at
           FROM (
             SELECT o.id, o.next_attempt_at,
                    ROW_NUMBER() OVER (PARTITION BY o.channel_id ORDER BY o.next_attempt_at, o.id) AS rank
             FROM outbox o
             JOIN flips f ON f.id = o.flip_id
             WHERE o.state = 'pending' AND o.next_attempt_at <= ?
               AND NOT EXISTS (
                 SELECT 1 FROM flips older_f
                 CROSS JOIN outbox older INDEXED BY outbox_flip ON older.flip_id = older_f.id
                 WHERE older_f.check_id = f.check_id AND older.channel_id = o.channel_id
                   AND older.state = 'pending' AND older.id < o.id)
           ) AS due
           JOIN outbox o ON o.id = due.id
           JOIN flips f ON f.id = o.flip_id
           JOIN checks c ON c.id = f.check_id
           JOIN channels ch ON ch.id = o.channel_id
           WHERE due.rank <= ?
           ORDER BY due.next_attempt_at, due.id
           LIMIT ?"#,
        now,
        per_channel,
        limit
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        let id = r.id;
        // An inner closure lets `?` bail out of this one row only.
        (|| -> DbResult<OutboxItem> {
            Ok(OutboxItem {
                id,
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
                channel: row_to_channel(
                    &r.channel_id,
                    r.channel_name,
                    &r.kind,
                    &r.config,
                    &r.channel_created_at,
                )?,
            })
        })()
        .map_err(|error| BadRow { id, error })
    })
    .collect())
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
