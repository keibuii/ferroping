//! SQLite storage.
//!
//! The database is the durable copy; the in-memory `Registry` is the fast copy.
//! Runtime columns of `checks` are written only by the writer task (see
//! `writer.rs`); everything here writes configuration or reads.
//!
//! Rust concepts shown here: `async fn`, the `?` operator for error propagation,
//! `From` impls that let `?` convert one error type into another, and sqlx's
//! `query!` macros, which check SQL against the real schema at compile time.

pub mod channels;
pub mod checks;
pub mod outbox;
pub mod pings;
pub mod settings;

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
pub use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use uuid::Uuid;

/// Errors from the storage layer.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// A stored value could not be decoded (should never happen).
    #[error("corrupt row: {0}")]
    Corrupt(String),
}

impl DbError {
    /// True when a `UNIQUE` constraint refused the write (e.g. a ping key that
    /// is already taken). Callers turn this into a "conflict" for the client.
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, DbError::Sqlx(sqlx::Error::Database(e)) if e.is_unique_violation())
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// Open (creating if needed) the database, apply tuning pragmas and migrations.
/// SQLite page cache per connection, in MiB, when the caller does not choose.
pub const DEFAULT_CACHE_MB: u32 = 16;

/// [`connect_tuned`] with the default page cache.
pub async fn connect(path: &Path) -> DbResult<SqlitePool> {
    connect_tuned(path, DEFAULT_CACHE_MB).await
}

/// Open the database with a page cache of `cache_mb` MiB per connection.
///
/// The cache matters for writes: the per-check pings index takes random
/// inserts, and pages that stay cached are not re-read for every batch.
pub async fn connect_tuned(path: &Path, cache_mb: u32) -> DbResult<SqlitePool> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| DbError::Corrupt(format!("{}: {e}", dir.display())))?;
    }
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        // Set before the first table exists (it can't change in WAL mode
        // afterwards). Bigger pages: fewer dirty pages per batch of pings.
        .page_size(16384)
        // WAL: readers never block the writer and vice versa.
        .journal_mode(SqliteJournalMode::Wal)
        // NORMAL is safe with WAL and much faster than FULL.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true)
        // Temp B-trees (used by the bulk INSERT…SELECT) stay in RAM: no temp
        // directory needed, which matters in the `scratch` container image.
        .pragma("temp_store", "MEMORY")
        // Negative cache_size means KiB rather than pages.
        .pragma("cache_size", format!("-{}", u64::from(cache_mb) * 1024));
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(pool)
}

/// Format a timestamp for storage: fixed-width RFC 3339, millisecond precision.
pub fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_ts(s: &str) -> DbResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.with_timezone(&Utc))
        .map_err(|e| DbError::Corrupt(format!("timestamp {s:?}: {e}")))
}

pub(crate) fn opt_ts(s: Option<String>) -> DbResult<Option<DateTime<Utc>>> {
    s.as_deref().map(parse_ts).transpose()
}

pub(crate) fn parse_uuid(s: &str) -> DbResult<Uuid> {
    Uuid::from_str(s).map_err(|e| DbError::Corrupt(format!("uuid {s:?}: {e}")))
}

pub(crate) fn parse_enum<T: FromStr>(s: &str) -> DbResult<T> {
    s.parse()
        .map_err(|_| DbError::Corrupt(format!("enum value {s:?}")))
}

#[cfg(test)]
pub(crate) mod tests;
