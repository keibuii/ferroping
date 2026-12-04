//! Reading ping logs and flips (writing happens in `tasks/writer/`), plus the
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
//! - Small pure encode/decode pairs (`kind_code`/`kind_from_code`, ...) that return
//!   `DbResult` on the decode side, so a bad stored value is an error, not a panic.
//! - `std::net::IpAddr` parsing and `octets()`, to store an address as 4 or 16 bytes.

use super::{DbError, DbResult, SqlitePool, parse_enum, parse_ts};
use crate::domain::model::{CheckId, Flip, PingKind};
use crate::domain::state::PingRecord;
use chrono::{DateTime, Utc};
use sqlx::Sqlite;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// The helpers below are the compact column encodings of migration 0002. They are
// only called from tests until the migration lands, hence the `allow`.

/// Integer code stored for a ping kind. The exit code itself lives in its own column.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn kind_code(kind: &PingKind) -> i64 {
    match kind {
        PingKind::Success => 0,
        PingKind::Start => 1,
        PingKind::Fail => 2,
        PingKind::Log => 3,
        PingKind::ExitCode(_) => 4,
    }
}

/// Inverse of [`kind_code`]. Code 4 needs a stored exit code that fits in a `u8`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn kind_from_code(code: i64, exit_code: Option<i64>) -> DbResult<PingKind> {
    Ok(match code {
        0 => PingKind::Success,
        1 => PingKind::Start,
        2 => PingKind::Fail,
        3 => PingKind::Log,
        4 => {
            let c = exit_code
                .and_then(|c| u8::try_from(c).ok())
                .ok_or_else(|| DbError::Corrupt(format!("bad exit code {exit_code:?}")))?;
            PingKind::ExitCode(c)
        }
        other => return Err(DbError::Corrupt(format!("unknown ping kind {other}"))),
    })
}

/// Integer code stored for an HTTP method; only the three ping methods exist.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn method_code(method: &str) -> DbResult<i64> {
    match method {
        "GET" => Ok(0),
        "HEAD" => Ok(1),
        "POST" => Ok(2),
        other => Err(DbError::Corrupt(format!("unknown method {other}"))),
    }
}

/// Inverse of [`method_code`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn method_from_code(code: i64) -> DbResult<&'static str> {
    match code {
        0 => Ok("GET"),
        1 => Ok("HEAD"),
        2 => Ok("POST"),
        other => Err(DbError::Corrupt(format!("unknown method code {other}"))),
    }
}

/// Time as integer milliseconds since the Unix epoch (sub-millisecond part is dropped).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

/// Inverse of [`ms`].
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn from_ms(ms: i64) -> DbResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| DbError::Corrupt(format!("timestamp out of range: {ms}")))
}

/// An IP address as 4 (IPv4) or 16 (IPv6) bytes. `None` when the text is not an
/// IP; the caller then stores the text as is.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn addr_to_blob(addr: &str) -> Option<Vec<u8>> {
    match addr.parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => Some(a.octets().to_vec()),
        IpAddr::V6(a) => Some(a.octets().to_vec()),
    }
}

/// Decode `remote_addr`. `kind` is SQLite's `typeof(remote_addr)`: a `blob` is
/// 4 or 16 address bytes, `text` is a value migrated as text, `null` is absent.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn addr_from_db(kind: &str, bytes: Option<Vec<u8>>) -> DbResult<Option<String>> {
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    match kind {
        "blob" => match bytes.len() {
            4 => {
                let o: [u8; 4] = bytes.try_into().expect("length checked");
                Ok(Some(Ipv4Addr::from(o).to_string()))
            }
            16 => {
                let o: [u8; 16] = bytes.try_into().expect("length checked");
                Ok(Some(Ipv6Addr::from(o).to_string()))
            }
            n => Err(DbError::Corrupt(format!("remote_addr blob of {n} bytes"))),
        },
        "text" => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| DbError::Corrupt(format!("remote_addr text: {e}"))),
        other => Err(DbError::Corrupt(format!("remote_addr type {other}"))),
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn kind_codes_round_trip() {
        for k in [
            PingKind::Success,
            PingKind::Start,
            PingKind::Fail,
            PingKind::Log,
            PingKind::ExitCode(0),
            PingKind::ExitCode(255),
        ] {
            let ec = k.exit_code().map(i64::from);
            assert_eq!(kind_from_code(kind_code(&k), ec).unwrap(), k);
        }
        assert_eq!(kind_code(&PingKind::Success), 0);
        assert_eq!(kind_code(&PingKind::ExitCode(3)), 4);
        assert!(kind_from_code(9, None).is_err());
        assert!(kind_from_code(4, None).is_err());
        assert!(kind_from_code(4, Some(256)).is_err());
    }

    #[test]
    fn method_codes_round_trip() {
        for (m, c) in [("GET", 0), ("HEAD", 1), ("POST", 2)] {
            assert_eq!(method_code(m).unwrap(), c);
            assert_eq!(method_from_code(c).unwrap(), m);
        }
        assert!(method_code("PUT").is_err());
        assert!(method_from_code(3).is_err());
    }

    #[test]
    fn ms_round_trip_keeps_milliseconds() {
        let t = Utc.with_ymd_and_hms(2026, 12, 4, 10, 11, 12).unwrap()
            + chrono::Duration::milliseconds(345);
        assert_eq!(ms(t), 1_796_379_072_345);
        assert_eq!(from_ms(ms(t)).unwrap(), t);
    }

    #[test]
    fn addr_round_trip() {
        for ip in ["192.0.2.7", "2001:db8::1:2:34", "::1"] {
            let b = addr_to_blob(ip).unwrap();
            assert_eq!(b.len(), if ip.contains(':') { 16 } else { 4 });
            assert_eq!(addr_from_db("blob", Some(b)).unwrap().as_deref(), Some(ip));
        }
        // A migrated text value is returned as is, even a 16-character IPv6 text.
        assert_eq!(
            addr_from_db("text", Some(b"2001:db8::1:2:34".to_vec()))
                .unwrap()
                .as_deref(),
            Some("2001:db8::1:2:34")
        );
        assert_eq!(addr_from_db("null", None).unwrap(), None);
        assert!(addr_from_db("blob", Some(vec![1, 2, 3])).is_err());
        assert_eq!(addr_to_blob("not-an-ip"), None);
    }
}
