//! Server-wide key/value settings (the `settings` table).
//!
//! Rust concepts shown here: `Option` for "no row", parsing a stored string back
//! into an integer with `?`-friendly error mapping, and the SQL upsert
//! (`ON CONFLICT ... DO UPDATE`) so one statement covers insert and update.

use super::{DbError, DbResult, SqlitePool};

/// Read a numeric setting; `None` if it was never set.
pub async fn get_u64(pool: &SqlitePool, key: &str) -> DbResult<Option<u64>> {
    let row = sqlx::query_scalar!("SELECT value FROM settings WHERE key = ?", key)
        .fetch_optional(pool)
        .await?;
    row.map(|v| {
        v.parse::<u64>()
            .map_err(|_| DbError::Corrupt(format!("setting {key} is not a number")))
    })
    .transpose()
}

/// Write (insert or replace) a numeric setting.
pub async fn set_u64(pool: &SqlitePool, key: &str, value: u64) -> DbResult<()> {
    let v = value.to_string();
    sqlx::query!(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        key,
        v
    )
    .execute(pool)
    .await?;
    Ok(())
}
