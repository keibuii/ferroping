//! The notification outbox: one row per (state change × channel) to notify.
//! Rows are written by the writer in the same transaction as the flip, so a
//! committed status change always has its notifications queued: there is no
//! gap between "status changed" and "message queued".
//!
//! After that, a row is lost only if its check or channel is deleted (the rows
//! cascade), if it is given up after the retry budget (`MAX_ATTEMPTS` tries,
//! about 25 hours, see `notify::dispatcher`), or if retention removes it
//! once it is `sent` or `failed` and 7 days old. A hard crash before the flip's
//! commit can still lose the flip itself (see the design spec, 7.5.1).
//!
//! Rust concepts shown here:
//! - Decoding each row on its own into a `Result` (`BadRow`), so one corrupt row
//!   is reported without hiding the rows behind it.
//! - Closures as parameters (`skip: impl Fn(..)`) so the caller's in-memory state
//!   (paused channels) can filter a query's results.
//! - `sqlx::query!` for compile-time checked SQL, even where the query planner
//!   needs hints (`INDEXED BY`, `CROSS JOIN`).

use chrono::{DateTime, Utc};

use super::channels::{ChannelRow, row_to_channel};
use super::{DbError, DbResult, SqlitePool, opt_ts, parse_enum, parse_ts, parse_uuid, ts};
use crate::domain::model::Flip;

/// A notification waiting to be sent, joined with everything needed to send it.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxItem {
    pub id: i64,
    pub attempts: i64,
    pub flip: Flip,
    pub check_name: String,
    pub last_ping_at: Option<DateTime<Utc>>,
    /// The end of the failing ping's body (`flips.detail`), if any.
    pub detail: Option<String>,
    pub channel: ChannelRow,
}

/// A due row that could not be decoded (a corrupt flip, check or channel).
/// Only its id is known for sure, so the caller can still mark it failed.
#[derive(Debug)]
pub struct BadRow {
    pub id: i64,
    pub error: DbError,
}

/// Pending rows whose `next_attempt_at <= now`, but only the oldest pending
/// row of each (check, channel) pair, at most `per_channel` rows of each
/// channel and `limit` in all. Channels for which `skip(channel_id)` is true
/// (paused by the dispatcher) are left out.
///
/// It works channel by channel: first the channels that have a due row, in
/// the order of their oldest one (one `outbox_channel_due` seek per channel),
/// then [`due_in_channel`] for each until `limit` rows are collected. Capping
/// per channel this way keeps one dead channel with a huge backlog from
/// filling the whole window and starving the others, and every query reads
/// only the rows it returns (plus any blocked ones it steps over), never the
/// whole backlog. (A single query with a window function ranked every due row
/// on each call: about half a second per pass on a 150k-row backlog.)
///
/// Each row is decoded on its own: one corrupt row comes back as `Err(BadRow)`
/// and the others stay usable. (Collecting into one `Result` would make a
/// single bad row hide every alert behind it.) The outer `Result` is only for
/// a query itself failing.
pub async fn due(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    per_channel: u32,
    limit: u32,
    skip: impl Fn(&str) -> bool,
) -> DbResult<Vec<Result<OutboxItem, BadRow>>> {
    let now_ts = ts(now);
    let channels = sqlx::query_scalar!(
        r#"SELECT id AS "id!: String" FROM (
             SELECT ch.id,
                    (SELECT MIN(o.next_attempt_at) FROM outbox o
                     WHERE o.channel_id = ch.id AND o.state = 'pending'
                       AND o.next_attempt_at <= ?) AS oldest
             FROM channels ch)
           WHERE oldest IS NOT NULL
           ORDER BY oldest, id"#,
        now_ts
    )
    .fetch_all(pool)
    .await?;
    let mut items = Vec::new();
    for channel_id in channels.iter().filter(|id| !skip(id)) {
        let room = limit.saturating_sub(u32::try_from(items.len()).unwrap_or(u32::MAX));
        if room == 0 {
            break;
        }
        items.extend(due_in_channel(pool, channel_id, now, per_channel.min(room)).await?);
    }
    Ok(items)
}

/// One channel's due rows, oldest first, at most `limit` of them, skipping
/// any row that has an older pending row for the same check and channel.
///
/// The rows come straight off `outbox_channel_due` (channel, state,
/// next_attempt_at, then rowid), already in `ORDER BY` order, so SQLite stops
/// after `limit` rows with no sort.
///
/// The `NOT EXISTS` keeps alerts in order: while an older row for the same
/// check and channel is pending (even one still waiting for its retry), the
/// newer one is not picked, so an Up never overtakes the Down it ends.
/// The subquery starts from the check's own flips (`flips_check_id`) and
/// then their outbox rows (`outbox_flip`). `CROSS JOIN` fixes that join
/// order and `INDEXED BY` the index: otherwise SQLite may start from the
/// channel's rows instead, and a channel with many pending rows (an outage
/// that took thousands of checks down) makes every candidate read all of them.
pub async fn due_in_channel(
    pool: &SqlitePool,
    channel_id: &str,
    now: DateTime<Utc>,
    limit: u32,
) -> DbResult<Vec<Result<OutboxItem, BadRow>>> {
    let now = ts(now);
    let limit = i64::from(limit);
    Ok(sqlx::query!(
        r#"SELECT o.id AS "id!", o.attempts, f.check_id, f.from_status, f.to_status, f.at, f.reason, f.detail,
                  c.name AS check_name, c.last_ping_at,
                  ch.id AS channel_id, ch.name AS channel_name, ch.kind, ch.config, ch.created_at AS channel_created_at
           FROM outbox o INDEXED BY outbox_channel_due
           JOIN flips f ON f.id = o.flip_id
           JOIN checks c ON c.id = f.check_id
           JOIN channels ch ON ch.id = o.channel_id
           WHERE o.channel_id = ? AND o.state = 'pending' AND o.next_attempt_at <= ?
             AND NOT EXISTS (
               SELECT 1 FROM flips older_f
               CROSS JOIN outbox older INDEXED BY outbox_flip ON older.flip_id = older_f.id
               WHERE older_f.check_id = f.check_id AND older.channel_id = o.channel_id
                 AND older.state = 'pending' AND older.id < o.id)
           ORDER BY o.next_attempt_at, o.id
           LIMIT ?"#,
        channel_id,
        now,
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
                detail: r.detail,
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

/// The earliest `next_attempt_at` of a pending row that is later than
/// `after`, if any: when a row that was not yet due at `after` becomes due.
///
/// Rows already due at `after` are left out on purpose. After a pass, such a
/// row is either held back behind an older row of its (check, channel), whose
/// own time is what matters, or on a paused channel, whose pause the
/// dispatcher tracks itself. Counting them would make the dispatcher wake at
/// once, again and again, for rows it cannot send yet.
pub async fn next_due_after(
    pool: &SqlitePool,
    after: DateTime<Utc>,
) -> DbResult<Option<DateTime<Utc>>> {
    let after = ts(after);
    let s = sqlx::query_scalar!(
        r#"SELECT MIN(next_attempt_at) AS "t?: String" FROM outbox
           WHERE state = 'pending' AND next_attempt_at > ?"#,
        after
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
