//! SQLite storage.
//!
//! The database is the durable copy; the in-memory `Registry` is the fast copy.
//! Runtime columns of `checks` are written only by the writer task (see
//! `tasks/writer/`); everything here writes configuration or reads.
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
    /// A file-system problem around the database file (missing, exists, no permission).
    #[error("{0}")]
    File(String),
}

impl DbError {
    /// True when a `UNIQUE` constraint refused the write (e.g. a ping key that
    /// is already taken). Callers turn this into a "conflict" for the client.
    pub fn is_unique_violation(&self) -> bool {
        matches!(self, DbError::Sqlx(sqlx::Error::Database(e)) if e.is_unique_violation())
    }

    /// True when SQLite gave up waiting for another connection's lock
    /// (`SQLITE_BUSY`, "database is locked", after `busy_timeout`). The
    /// code sqlx reports is the extended one (e.g. 517, BUSY_SNAPSHOT); its
    /// low byte is the primary code, 5.
    pub fn is_busy(&self) -> bool {
        matches!(self, DbError::Sqlx(sqlx::Error::Database(e))
            if e.code().and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == 5))
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// SQLite page cache per connection, in MiB, when the caller does not choose.
pub const DEFAULT_CACHE_MB: u32 = 16;

/// The writer's page cache, in MiB, by default (`writer_cache_mb`). With a
/// full database of 100 000 checks it saved 30% more pings per second than
/// 16 MiB, for ~50 MiB more RSS (bench/RESULTS.md, 2026-12-05).
pub const DEFAULT_WRITER_CACHE_MB: u32 = 64;

/// Pool connections shared by HTTP handlers, the dispatcher and retention.
/// The pool holds one more, which the writer keeps for itself.
pub const SHARED_CONNECTIONS: u32 = 8;

/// Open (creating if needed) the database, apply tuning pragmas and migrations,
/// with the default page cache. See [`connect_tuned`].
pub async fn connect(path: &Path) -> DbResult<SqlitePool> {
    connect_tuned(path, DEFAULT_CACHE_MB).await
}

/// Open the database with a page cache of `cache_mb` MiB per connection.
///
/// The cache matters for writes: the writer appends to the small `pings_new`
/// table, and the periodic merge writes sorted runs into the big per-check
/// index of `pings_main`. Pages that stay cached are not re-read every batch.
pub async fn connect_tuned(path: &Path, cache_mb: u32) -> DbResult<SqlitePool> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| DbError::Corrupt(format!("{}: {e}", dir.display())))?;
    }
    make_db_files_private(path)
        .map_err(|e| DbError::Corrupt(format!("{}: {e}", path.display())))?;
    let opts = tuned_options(path, cache_mb).create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        // The writer keeps one connection for itself (`writer::run_writer`);
        // everyone else shares the rest.
        .max_connections(SHARED_CONNECTIONS + 1)
        .connect_with(opts)
        .await?;
    let migrator = sqlx::migrate!("./migrations");
    // Migration 0002 rewrites every ping row, so on a big database it can take
    // minutes. Say so in the log, or the server looks hung.
    let pending = pending_migrations(&applied_versions(&pool).await);
    let started = std::time::Instant::now();
    if pending > 0 {
        tracing::info!(
            pending,
            "running database migrations; a large database can take minutes"
        );
    }
    migrator.run(&pool).await?;
    if pending > 0 {
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "database migrations done"
        );
    }
    Ok(pool)
}

/// Versions already applied, from sqlx's bookkeeping table. A missing table
/// (fresh database) or any read error gives an empty list: this is only used
/// for logging, and `migrate!().run` reports real errors itself.
async fn applied_versions(pool: &SqlitePool) -> Vec<i64> {
    sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations WHERE success = 1")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
}

/// How many embedded migrations are not in `applied`. Pure, so it is easy to test.
fn pending_migrations(applied: &[i64]) -> usize {
    sqlx::migrate!("./migrations")
        .migrations
        .iter()
        .filter(|m| !m.migration_type.is_down_migration() && !applied.contains(&m.version))
        .count()
}

/// The connection options shared by the server and `ferroping backup`: WAL,
/// the pragmas, and a `busy_timeout`. Callers decide `create_if_missing`.
fn tuned_options(path: &Path, cache_mb: u32) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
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
        .pragma("cache_size", format!("-{}", u64::from(cache_mb) * 1024))
        // After a checkpoint, shrink a WAL that a burst grew back to 64 MiB
        // instead of leaving it at its high-water mark forever.
        .pragma("journal_size_limit", "67108864")
}

/// Open an existing database with ONE connection, without migrations.
///
/// For `ferroping backup`, which may run next to a live server that an older
/// binary owns: a newer binary applying migrations to that file would break the
/// running server. Refuses a missing file and creates nothing (no directory, no
/// `-wal` of a new file).
pub async fn open_existing(path: &Path) -> DbResult<SqlitePool> {
    if !path.is_file() {
        return Err(DbError::File(format!(
            "{}: database file does not exist",
            path.display()
        )));
    }
    let opts = tuned_options(path, DEFAULT_CACHE_MB).create_if_missing(false);
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?)
}

/// Write a consistent, compacted copy of the database to `dest`.
///
/// Uses `VACUUM INTO`, which reads a snapshot inside one read transaction, so it
/// is safe while the server writes (WAL). `dest` is created here with
/// `create_new` (so an existing file, even an empty one, is refused and a race
/// cannot overwrite) and with mode 0600 *before* SQLite writes into it: it holds
/// secret ping keys and settings. SQLite accepts an empty target file. On
/// failure the half-made `dest` is removed.
pub async fn backup_to(pool: &SqlitePool, dest: &Path) -> DbResult<()> {
    let fail = |e: std::io::Error| DbError::File(format!("{}: {e}", dest.display()));
    let dest_str = dest
        .to_str()
        .ok_or_else(|| DbError::File(format!("{}: path is not UTF-8", dest.display())))?;
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    drop(open.open(dest).map_err(fail)?);
    match sqlx::query("VACUUM INTO ?")
        .bind(dest_str)
        .execute(pool)
        .await
    {
        Ok(_) => Ok(()),
        Err(e) => {
            // Say so if the half-made file stays behind: the next run would
            // otherwise fail with "File exists" and no hint why.
            if let Err(rm) = std::fs::remove_file(dest) {
                tracing::warn!(dest = %dest.display(), error = %rm, "could not remove partial backup");
            }
            Err(e.into())
        }
    }
}

/// Create `dir` (and parents) with mode 0o700, or tighten it to 0o700 if it
/// already exists with wider permissions (logged at info; never an error for
/// being too open). If we may not change an existing directory (EPERM), it
/// warns and continues. No-op on non-unix platforms.
///
/// Why: the data directory holds the database (ping keys, webhook secrets),
/// the cookie key and ACME account keys; other local users must not read them.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if dir.is_dir() {
            tighten(dir, 0o700)
        } else {
            // `recursive(true)` applies the mode to every directory it creates.
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Set an existing file or directory to `mode` if it differs (unix only).
///
/// A path that does not exist is skipped. If we are not allowed to change it
/// (it belongs to another user, e.g. a shared bind mount), startup must not
/// fail: setups that worked before keep working, with a warning. Any other
/// error still propagates.
#[cfg(unix)]
pub(crate) fn tighten(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let current = match std::fs::metadata(path) {
        Ok(m) => m.permissions().mode() & 0o777,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if current == mode {
        return Ok(());
    }
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)) {
        Ok(()) => {
            tracing::info!(path = %path.display(), old_mode = format!("{current:o}"), new_mode = format!("{mode:o}"), "tightened permissions");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            tracing::warn!(path = %path.display(), mode = format!("{current:o}"), error = %e, "could not restrict permissions");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Make the database file (and any leftover `-wal`/`-shm`) readable by the
/// service user only. A missing main file is pre-created with mode 0o600, so
/// there is no window with a wider mode; SQLite gives new `-wal`/`-shm` files
/// the main file's permission bits. No-op on non-unix platforms.
fn make_db_files_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        for suffix in ["", "-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            tighten(Path::new(&name), 0o600)?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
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
