//! Reading ping logs and flips (writing happens in `tasks/writer.rs`), plus the
//! staged-ping merge that both the writer and retention run.
//!
//! Pings are stored in two tables (`pings_new`, `pings_main`) and read through
//! the `pings` view, so every read here goes through the view and only
//! `merge_staged` touches the two tables directly.
//!
//! Rust concepts shown here:
//! - `impl Acquire<'c>`: one function that accepts either a pool or a single
//!   connection, so the writer can merge on its own connection and retention on
//!   the pool.
//! - Iterator chains (`into_iter().map(..).collect::<Result<_, _>>()`) that turn
//!   rows into domain values and stop at the first decode error.

use super::{DbResult, SqlitePool, parse_enum, parse_ts};
use crate::domain::model::{CheckId, Flip, PingKind};
use crate::domain::state::PingRecord;
use sqlx::Sqlite;

/// Newest first.
pub async fn list_for_check(
    pool: &SqlitePool,
    id: CheckId,
    limit: u32,
) -> DbResult<Vec<PingRecord>> {
    let id_s = id.to_string();
    let limit = i64::from(limit);
    sqlx::query!(
        r#"SELECT kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms
           FROM pings WHERE check_seq = (SELECT seq FROM checks WHERE id = ?) ORDER BY id DESC LIMIT ?"#,
        id_s,
        limit
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        Ok(PingRecord {
            check_id: id,
            kind: PingKind::from_parts(&r.kind, r.exit_code)
                .map_err(|e| super::DbError::Corrupt(e.to_string()))?,
            rid: r.rid,
            at: parse_ts(&r.received_at)?,
            method: r.method,
            remote_addr: r.remote_addr,
            user_agent: r.user_agent,
            body: r.body,
            duration_ms: r.duration_ms,
        })
    })
    .collect()
}

/// Newest first.
pub async fn list_flips(pool: &SqlitePool, id: CheckId, limit: u32) -> DbResult<Vec<Flip>> {
    let id_s = id.to_string();
    let limit = i64::from(limit);
    sqlx::query!(
        "SELECT from_status, to_status, at, reason FROM flips WHERE check_id = ? ORDER BY id DESC LIMIT ?",
        id_s,
        limit
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        Ok(Flip {
            check_id: id,
            from: parse_enum(&r.from_status)?,
            to: parse_enum(&r.to_status)?,
            at: parse_ts(&r.at)?,
            reason: r.reason,
        })
    })
    .collect()
}

/// Move staged pings into `pings_main`, sorted by check so the index is
/// written page by page. Returns the number of rows moved.
///
/// Safe to call from any connection at any time: it is one transaction, and
/// SQLite runs write transactions one after another. The writer passes its own
/// connection; retention and tests pass the pool.
pub async fn merge_staged<'c>(
    conn: impl sqlx::Acquire<'c, Database = Sqlite>,
) -> Result<u64, sqlx::Error> {
    let mut tx = conn.begin().await?;
    let moved = sqlx::query(
        "INSERT INTO pings_main (id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms)
         SELECT id, check_seq, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms
         FROM pings_new ORDER BY check_seq, id",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("DELETE FROM pings_new")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(moved)
}
