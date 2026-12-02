//! Reading ping logs and flips (writing happens in `writer.rs`).

use super::{DbResult, SqlitePool, parse_enum, parse_ts};
use crate::model::{CheckId, Flip, PingKind};
use crate::state::PingRecord;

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
