//! Reading ping logs and flips (writing happens in `tasks/writer/`), plus the
//! staged-ping merge the writer runs, which also trims each check's history.
//!
//! Pings are stored in two tables (`pings_new`, `pings_main`) and read through
//! the `pings` view, so every read here goes through the view and only
//! `merge_staged` touches the two tables directly.
//!
//! Rust concepts shown here:
//! - `Connection::begin_with`: a transaction opened by a chosen statement
//!   (`BEGIN IMMEDIATE`) instead of sqlx's default deferred `BEGIN`.
//! - `slice::chunks(n)`: cutting the merged checks into fixed-size groups, each
//!   trimmed and copied before the next.
//! - Iterator chains (`into_iter().map(..).collect::<Result<_, _>>()`) that turn
//!   rows into domain values and stop at the first decode error.
//! - Small pure encode/decode pairs (`kind_code`/`kind_from_code`, ...) that return
//!   `DbResult` on the decode side, so a bad stored value is an error, not a panic.
//! - `std::net::IpAddr` parsing and `octets()`, to store an address as 4 or 16 bytes.

use super::{DbError, DbResult, SqlitePool, parse_enum, parse_ts};
use crate::domain::model::{CheckId, Flip, PingKind};
use crate::domain::state::PingRecord;
use chrono::{DateTime, Utc};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// The helpers below are the compact column encodings of migration 0002: the
// writer encodes with them (`tasks/writer/`), the reads here decode.

/// Integer code stored for a ping kind. The exit code itself lives in its own column.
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
pub(crate) fn method_code(method: &str) -> DbResult<i64> {
    match method {
        "GET" => Ok(0),
        "HEAD" => Ok(1),
        "POST" => Ok(2),
        other => Err(DbError::Corrupt(format!("unknown method {other}"))),
    }
}

/// Inverse of [`method_code`].
pub(crate) fn method_from_code(code: i64) -> DbResult<&'static str> {
    match code {
        0 => Ok("GET"),
        1 => Ok("HEAD"),
        2 => Ok("POST"),
        other => Err(DbError::Corrupt(format!("unknown method code {other}"))),
    }
}

/// Time as integer milliseconds since the Unix epoch (sub-millisecond part is dropped).
pub(crate) fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

/// Inverse of [`ms`].
pub(crate) fn from_ms(ms: i64) -> DbResult<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| DbError::Corrupt(format!("timestamp out of range: {ms}")))
}

/// An IP address as 4 (IPv4) or 16 (IPv6) bytes. `None` when the text is not an
/// IP; the caller then stores the text as is.
pub(crate) fn addr_to_blob(addr: &str) -> Option<Vec<u8>> {
    match addr.parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => Some(a.octets().to_vec()),
        IpAddr::V6(a) => Some(a.octets().to_vec()),
    }
}

/// Decode `remote_addr`. `kind` is SQLite's `typeof(remote_addr)`: a `blob` is
/// 4 or 16 address bytes, `text` is a value migrated as text, `null` is absent.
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
///
/// Ordered by the ping number `n`, not by `id`: within one check `n` follows
/// the order pings arrived in, and `(check_seq, n)` is the only index on both
/// tables. SQLite then reads each table's index backwards and merges the two
/// streams (`MERGE (UNION ALL)`), stopping after `limit` rows, instead of
/// reading every stored ping of the check and sorting it. That plan needs `n`
/// in the selected columns (it is), which `recent_pings_read_uses_the_index`
/// checks.
pub async fn list_for_check(
    pool: &SqlitePool,
    id: CheckId,
    limit: u32,
) -> DbResult<Vec<PingRecord>> {
    let id_s = id.to_string();
    let limit = i64::from(limit);
    // `typeof` tells raw address bytes from a text value migrated by 0002; the
    // CAST hands both over as bytes, so one Rust type reads either.
    sqlx::query!(
        r#"SELECT n AS "n!: i64", kind AS "kind!: i64", exit_code, rid,
                  received_at AS "received_at!: i64", method AS "method!: i64",
                  typeof(remote_addr) AS "addr_type!: String",
                  CAST(remote_addr AS BLOB) AS "remote_addr: Vec<u8>",
                  user_agent, body AS "body!: String", duration_ms
           FROM pings WHERE check_seq = (SELECT seq FROM checks WHERE id = ?) ORDER BY n DESC LIMIT ?"#,
        id_s,
        limit
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| {
        Ok(PingRecord {
            check_id: id,
            n: r.n,
            kind: kind_from_code(r.kind, r.exit_code)?,
            rid: r.rid,
            at: from_ms(r.received_at)?,
            method: method_from_code(r.method)?.to_string(),
            remote_addr: addr_from_db(&r.addr_type, r.remote_addr)?,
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

/// What one merge did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeStats {
    /// Staged rows written into `pings_main` (new rows plus replacements).
    pub moved: u64,
    /// Staged rows whose `(check_seq, n)` was already taken, so they replaced
    /// the stored row. Zero on every normal path; see `ON CONFLICT` below.
    pub conflicts: u64,
}

/// Staged checks handled per trim-then-insert step of a merge. The DELETE of a
/// group loads the index pages its INSERT writes next; with groups they are
/// still in the page cache (one pass over all checks lost them). Flat between
/// 500 and 2 000 in the benchmark, so a constant, not a setting.
pub const MERGE_GROUP_CHECKS: usize = 1000;

/// Per staged check, its newest staged number. A temp table (in memory:
/// `temp_store = MEMORY`), private to the connection that runs the merge.
pub(crate) const MERGE_MAX_SQL: &str = "CREATE TEMP TABLE IF NOT EXISTS merge_max \
     (check_seq INTEGER PRIMARY KEY, max_n INTEGER NOT NULL)";

/// Delete the stored rows of the group's checks that fall out of the newest K
/// (?1 = K, ?2..?3 = the group's `check_seq` bounds). `CROSS JOIN` keeps
/// `merge_max` the outer loop, so each check is one range search of
/// `pings_main_check_n`, never a scan of `pings_main`.
pub(crate) const MERGE_TRIM_SQL: &str = "DELETE FROM pings_main WHERE id IN \
     (SELECT m.id FROM temp.merge_max AS s \
      CROSS JOIN pings_main AS m ON m.check_seq = s.check_seq AND m.n <= s.max_n - ?1 \
      WHERE s.check_seq BETWEEN ?2 AND ?3)";

/// Copy the group's staged rows that are among the newest K (same parameters),
/// in `(check_seq, n)` order so `pings_main_check_n` is written page by page.
/// `id` last in the order: of two staged rows with one number, the later wins.
/// The order names `s.check_seq` (equal to `p.check_seq`): SQLite then sees it
/// is already the loop order and needs no sort (with `p.check_seq` it adds a
/// temp B-tree for the whole group).
/// The `WHERE` also keeps SQLite from reading `ON CONFLICT` as a join
/// constraint of the SELECT (SQLite's UPSERT docs, "parsing ambiguity").
pub(crate) const MERGE_INSERT_SQL: &str = "INSERT INTO pings_main \
     (id, check_seq, n, kind, exit_code, rid, received_at, method, remote_addr, user_agent, body, duration_ms) \
     SELECT p.id, p.check_seq, p.n, p.kind, p.exit_code, p.rid, p.received_at, p.method, \
            p.remote_addr, p.user_agent, p.body, p.duration_ms \
     FROM temp.merge_max AS s \
     CROSS JOIN pings_new AS p ON p.check_seq = s.check_seq AND p.n > s.max_n - ?1 \
     WHERE s.check_seq BETWEEN ?2 AND ?3 ORDER BY s.check_seq, p.n, p.id \
     ON CONFLICT (check_seq, n) DO UPDATE SET \
       id = excluded.id, kind = excluded.kind, exit_code = excluded.exit_code, rid = excluded.rid, \
       received_at = excluded.received_at, method = excluded.method, remote_addr = excluded.remote_addr, \
       user_agent = excluded.user_agent, body = excluded.body, duration_ms = excluded.duration_ms";

/// Move staged pings into `pings_main` and trim each staged check to its
/// newest `keep` pings, in one transaction.
///
/// 1. `temp.merge_max` gets each staged check's newest number `max_n`.
/// 2. The staged checks, in `check_seq` order, are cut into groups of
///    [`MERGE_GROUP_CHECKS`]. Per group: delete the stored rows with
///    `n <= max_n - keep` ([`MERGE_TRIM_SQL`]), then copy the staged rows with
///    `n > max_n - keep` in `(check_seq, n)` order ([`MERGE_INSERT_SQL`]).
///    Staged pings older than the newest `keep` are never copied.
/// 3. Empty `pings_new`.
///
/// Only checks with staged pings are trimmed: after `keep` is lowered, a check
/// that gets no new ping keeps its rows. Staged rows of a deleted check are
/// already gone (`ON DELETE CASCADE`), so they never reach `merge_max`.
///
/// A staged ping whose `(check_seq, n)` already exists (a hand edit, a restore)
/// must not make the merge fail, or every later merge would fail the same way
/// and `pings_new` would grow forever. So it replaces the stored row, every
/// column including `id` (it is the ping that really came last, and reads order
/// by `id`), and is counted in [`MergeStats::conflicts`]. A staged `id` that
/// already exists in `pings_main` under another key would still fail the merge;
/// `pings_new`'s AUTOINCREMENT makes that impossible on normal paths (only a
/// hand edit could cause it).
///
/// Safe to call from any connection at any time: it is one `IMMEDIATE`
/// transaction, so it waits (up to `busy_timeout`) for another writer instead
/// of failing. It takes one connection, not a pool: the transaction and the
/// temp table both live on it. The writer passes its own.
pub async fn merge_staged(
    conn: &mut sqlx::SqliteConnection,
    keep: u32,
) -> Result<MergeStats, sqlx::Error> {
    let keep = i64::from(keep);
    // `BEGIN IMMEDIATE` takes the write lock now, waiting for it under
    // `busy_timeout`. A plain (deferred) BEGIN would read pings_new first and
    // ask for the lock only at the first write; SQLite cannot wait at that
    // point (the read snapshot would go stale), so if another connection
    // (retention, the API) writes meanwhile the merge fails at once with
    // SQLITE_BUSY or SQLITE_BUSY_SNAPSHOT.
    let mut tx = sqlx::Connection::begin_with(conn, "BEGIN IMMEDIATE").await?;
    sqlx::query(MERGE_MAX_SQL).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM temp.merge_max")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO temp.merge_max SELECT check_seq, MAX(n) FROM pings_new GROUP BY check_seq",
    )
    .execute(&mut *tx)
    .await?;
    // Exact conflict count, before anything moves: every staged row inside the
    // newest `keep` that will not create a new row. That is a key already in
    // pings_main, or a key staged twice (the second copy replaces the first).
    // Rows outside the newest `keep` are never copied, so they are not counted;
    // and the trim never deletes a key inside it, so it cannot hide a conflict.
    let conflicts: i64 = sqlx::query_scalar(
        "WITH k AS (SELECT p.check_seq, p.n FROM temp.merge_max AS s \
           CROSS JOIN pings_new AS p ON p.check_seq = s.check_seq AND p.n > s.max_n - ?1) \
         SELECT (SELECT COUNT(*) FROM k) - (SELECT COUNT(*) FROM (SELECT DISTINCT check_seq, n FROM k) AS d \
           WHERE NOT EXISTS (SELECT 1 FROM pings_main AS m WHERE m.check_seq = d.check_seq AND m.n = d.n))",
    )
    .bind(keep)
    .fetch_one(&mut *tx)
    .await?;
    let seqs: Vec<i64> =
        sqlx::query_scalar("SELECT check_seq FROM temp.merge_max ORDER BY check_seq")
            .fetch_all(&mut *tx)
            .await?;
    let mut moved = 0;
    for group in seqs.chunks(MERGE_GROUP_CHECKS) {
        // `chunks` never yields an empty slice, so both ends exist.
        let (lo, hi) = (group[0], group[group.len() - 1]);
        // Trim first: the DELETE loads the index pages the INSERT writes next.
        sqlx::query(MERGE_TRIM_SQL)
            .bind(keep)
            .bind(lo)
            .bind(hi)
            .execute(&mut *tx)
            .await?;
        moved += sqlx::query(MERGE_INSERT_SQL)
            .bind(keep)
            .bind(lo)
            .bind(hi)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    sqlx::query("DELETE FROM pings_new")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(MergeStats {
        moved,
        conflicts: u64::try_from(conflicts).unwrap_or(0),
    })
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
