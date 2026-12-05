//! Application wiring: builds shared state, spawns background tasks and serves HTTP.
//!
//! Rust concepts shown here:
//! - `#[derive(Clone)]` on a struct of `Arc`s: cloning `AppState` is cheap (it
//!   only bumps reference counts), so every request handler gets its own copy.
//! - Graceful shutdown in order: stop the tasks that feed the writer, set the
//!   writer's `watch` "drain" flag so it writes what is queued and exits (even
//!   if some `Sender` is still alive), then checkpoint and close the database.
//! - `std::future::poll_fn` builds a future by hand: here it polls several
//!   `JoinHandle`s and finishes with whichever task ends first.
//! - `tokio::select!` races futures; `tokio::pin!` lets a future be polled in
//!   one `select!` and then awaited to completion afterwards.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use sqlx::SqlitePool;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::common::clock::{Clock, SystemClock};
use crate::common::config::Config;
use crate::common::metrics::Metrics;
use crate::domain::state::Registry;
use crate::notify::dispatcher::{Dispatcher, spawn_dispatcher};
use crate::tasks::scheduler::{SchedulerHandle, spawn_scheduler};
use crate::tasks::writer::{WriteEvent, WriterConfig, spawn_writer};
use crate::{db, http};

/// Everything a request handler or background task may need.
#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub registry: Arc<Registry>,
    pub pool: SqlitePool,
    pub writer_tx: mpsc::Sender<WriteEvent>,
    pub scheduler: SchedulerHandle,
    pub outbox_wake: Arc<Notify>,
    pub metrics: Arc<Metrics>,
    pub clock: Arc<dyn Clock>,
    pub http: reqwest::Client,
    /// Encrypts dashboard session cookies.
    pub cookie_key: axum_extra::extract::cookie::Key,
    /// Held by every change to check or channel configuration. Each change
    /// reads, validates, writes the database and then updates memory; two at
    /// once could interleave and leave the database and the registry holding
    /// different configs. Admin traffic is low, so one lock costs nothing.
    pub config_lock: Arc<tokio::sync::Mutex<()>>,
    /// Wrong dashboard passwords and API keys, per client IP.
    pub auth_failures: Arc<crate::http::rate_limit::FailureLimiter>,
    /// `base_url` reduced to `scheme://host:port`, computed once for the
    /// same-origin check.
    pub base_origin: Arc<str>,
    /// Bumped at logout; a session cookie is valid only for the epoch it was
    /// issued in. Persisted in `settings` so a restart does not revive sessions.
    pub session_epoch: Arc<std::sync::atomic::AtomicU64>,
}

/// Test hook: `Paused` keeps the writer queue but never drains it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterMode {
    Normal,
    Paused,
}

/// Background tasks owned by the application.
///
/// Each task should run until shutdown. If one ends early (a panic, or a bug
/// that returns), ferroping would keep answering HTTP while no longer saving
/// pings, flipping checks or sending alerts: a monitor that is silently blind.
/// `first_exit` lets `run` notice that and stop the process instead, so the
/// service manager restarts it.
pub struct Background {
    /// `None` once the task has been awaited (a finished `JoinHandle` must not
    /// be polled again).
    writer: Option<JoinHandle<()>>,
    others: Vec<(&'static str, Option<JoinHandle<()>>)>,
    _paused_rx: Option<mpsc::Receiver<WriteEvent>>,
    /// Set to `true` at shutdown: the writer stops waiting for new events,
    /// writes what is already queued and exits.
    drain: watch::Sender<bool>,
    /// Exclusive lock on `<data_dir>/ferroping.lock`, released when dropped
    /// (after the writer has flushed). See `lock_data_dir`.
    _lock: std::fs::File,
}

impl Background {
    /// Resolves when any background task ends, with its name and how it ended.
    /// Never resolves while all tasks are still running.
    pub async fn first_exit(&mut self) -> (&'static str, Result<(), tokio::task::JoinError>) {
        std::future::poll_fn(|cx| {
            let tasks = std::iter::once(("writer", &mut self.writer))
                .chain(self.others.iter_mut().map(|(name, h)| (*name, h)));
            for (name, slot) in tasks {
                if let Some(h) = slot
                    && let std::task::Poll::Ready(res) = std::pin::Pin::new(h).poll(cx)
                {
                    *slot = None;
                    return std::task::Poll::Ready((name, res));
                }
            }
            std::task::Poll::Pending
        })
        .await
    }

    /// Stop background tasks, let the writer flush everything queued, then
    /// checkpoint and close the database. Call after the HTTP server has
    /// stopped, so no ping handler is still queueing.
    pub async fn shutdown(self, state: AppState) {
        // 1. The scheduler, dispatcher and retention use the pool and (the
        //    scheduler) the writer channel. Stopping them first means no
        //    `down` flip can be queued after the writer has drained.
        let others: Vec<_> = self.others.into_iter().filter_map(|(_, h)| h).collect();
        for h in &others {
            h.abort();
        }
        for h in others {
            let _ = h.await;
        }
        let pool = state.pool.clone();
        drop(state);
        // 2. Drain the writer. It writes what is queued, merges staged pings
        //    and closes its own connection (step 3) before it returns.
        let _ = self.drain.send(true);
        if let Some(writer) = self.writer {
            match tokio::time::timeout(WRITER_JOIN_TIMEOUT, writer).await {
                Ok(Ok(())) => tracing::info!("writer flushed"),
                // Panicked (or was cancelled): whatever it still held is
                // lost. Its connection went back with the unwinding, so
                // checkpointing and closing below is still safe.
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "writer ended abnormally during shutdown")
                }
                Err(_) => {
                    // It still holds its connection, so `pool.close()` would
                    // wait for it forever. SQLite replays the WAL on the next
                    // start; nothing committed is lost.
                    tracing::warn!(
                        "writer did not finish within its join timeout; database left open"
                    );
                    return;
                }
            }
        } // else: already ended (and reported by `first_exit`)
        // 4. Fold the WAL into the database file and truncate it, so the
        //    `.db` file alone is a complete copy (backups, `cp`).
        match sqlx::query_as::<_, (i64, i64, i64)>("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&pool)
            .await
        {
            Ok((0, _, _)) => tracing::info!("database checkpointed"),
            Ok(_) => tracing::warn!("WAL checkpoint was blocked by a reader; WAL not truncated"),
            Err(e) => tracing::warn!(error = %e, "WAL checkpoint failed"),
        }
        // 5. Wait for every connection to come back and close it.
        pool.close().await;
    }
}

pub async fn build(
    cfg: Config,
    clock: Arc<dyn Clock>,
) -> anyhow::Result<(Router, AppState, Background)> {
    build_with(cfg, clock, WriterMode::Normal).await
}

/// Take an exclusive lock on the data directory, or fail if another ferroping
/// holds it.
///
/// Two processes on one database would each trust their own in-memory
/// registry: pings reaching one are unknown to the other's scheduler (false
/// DOWN alerts), and both dispatchers would send the same outbox rows. SQLite's
/// own locking cannot prevent that, so we refuse to start instead. The OS drops
/// the lock when the process exits, even after a crash or `kill -9`.
fn lock_data_dir(dir: &std::path::Path) -> anyhow::Result<std::fs::File> {
    db::ensure_private_dir(dir)
        .with_context(|| format!("cannot create data_dir {}", dir.display()))?;
    let path = dir.join("ferroping.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another ferroping is already using {}; run only one instance per data_dir",
            dir.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot lock {}", path.display()))
        }
    }
}

pub async fn build_with(
    cfg: Config,
    clock: Arc<dyn Clock>,
    mode: WriterMode,
) -> anyhow::Result<(Router, AppState, Background)> {
    let lock = lock_data_dir(&cfg.data_dir)?;
    let pool = db::connect_tuned(&cfg.database_path(), cfg.sqlite_cache_mb)
        .await
        .with_context(|| format!("opening database {}", cfg.database_path().display()))?;

    let registry = Arc::new(Registry::new());
    let loaded = db::checks::load_all(&pool).await?;
    for check in loaded.checks {
        registry.insert(check);
    }
    // A corrupt row must not take every other check down with it: report it
    // loudly and keep going. The `ferroping_checks_unreadable` metric counts
    // them; `/readyz` deliberately does not fail for it (see `http/ops.rs`).
    for (id, err) in &loaded.unreadable {
        tracing::error!(check_id = %id, error = %err, "check could not be loaded; skipping it");
    }
    tracing::info!(
        checks = registry.len(),
        unreadable = loaded.unreadable.len(),
        "loaded checks"
    );

    let metrics = Arc::new(Metrics::default());
    metrics.checks_unreadable.store(
        loaded.unreadable.len() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    // While ferroping was stopped nobody could ping it, so a check that looks
    // overdue now may be perfectly healthy. Startup counts as an impairment:
    // new DOWN flips wait one grace period for the job to report in.
    metrics.note_impaired(clock.now());
    // A fresh instance has committed nothing yet; starting at "now" keeps the
    // stalled-writer alert quiet until a real batch is overdue.
    metrics.writer_last_batch_secs.store(
        clock.now().timestamp(),
        std::sync::atomic::Ordering::Relaxed,
    );
    let outbox_wake = Arc::new(Notify::new());
    let (writer_tx, writer_rx) = mpsc::channel(cfg.writer_queue_capacity);
    let (drain, drain_rx) = watch::channel(false);
    let (writer, paused_rx) = match mode {
        WriterMode::Normal => (
            spawn_writer(
                pool.clone(),
                writer_rx,
                WriterConfig {
                    batch_max: cfg.writer_batch_max,
                    flush_interval: Duration::from_millis(cfg.writer_flush_ms),
                    pings_kept: cfg.pings_kept_per_check,
                    cache_mb: cfg.writer_cache_mb,
                },
                outbox_wake.clone(),
                metrics.clone(),
                clock.clone(),
                drain_rx,
            ),
            None,
        ),
        WriterMode::Paused => (tokio::spawn(async {}), Some(writer_rx)),
    };

    let (scheduler, scheduler_task) = spawn_scheduler(
        registry.clone(),
        writer_tx.clone(),
        clock.clone(),
        metrics.clone(),
    );
    for c in registry.list() {
        if let Some(d) = crate::domain::schedule::deadline(&c) {
            scheduler.schedule(c.id, d);
        }
    }

    // Notification client: no proxy, a DNS resolver that drops blocked
    // addresses and a redirect policy that checks every hop (`notify::target`).
    // It trusts the system's CA certificates, or the bundled ones on a host
    // that has none (`notify::ca_roots`).
    let policy = cfg.target_policy();
    let notify_client = || {
        crate::notify::target::client_builder(policy)
            .user_agent(concat!("ferroping/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(10))
    };
    let (http_client, ca_roots) =
        crate::notify::ca_roots::build_with_fallback(notify_client(), || {
            notify_client().tls_certs_only(crate::notify::ca_roots::bundled())
        })
        .context("building HTTP client")?;
    if let crate::notify::ca_roots::CaRoots::Bundled { system_error } = ca_roots {
        tracing::warn!(
            reason = %system_error,
            "no usable system CA certificates; alerts use the CA certificates bundled in ferroping, \
             which are only as recent as this release (install ca-certificates or set SSL_CERT_FILE)"
        );
    }

    let session_epoch = db::settings::get_u64(&pool, crate::http::dashboard::auth::EPOCH_KEY)
        .await?
        .unwrap_or(0);
    let cookie_key = crate::http::dashboard::auth::load_or_create_key(&cfg)?;
    let base_origin: Arc<str> = crate::http::dashboard::auth::normalize_origin(&cfg.base_url)
        .unwrap_or_default()
        .into();
    let state = AppState {
        cfg: Arc::new(cfg),
        registry,
        pool,
        writer_tx,
        scheduler,
        outbox_wake,
        metrics,
        clock,
        http: http_client,
        cookie_key,
        config_lock: Arc::new(tokio::sync::Mutex::new(())),
        auth_failures: Default::default(),
        base_origin,
        session_epoch: Arc::new(std::sync::atomic::AtomicU64::new(session_epoch)),
    };
    let dispatcher = spawn_dispatcher(
        Dispatcher {
            pool: state.pool.clone(),
            http: state.http.clone(),
            base_url: state.cfg.base().to_string(),
            metrics: state.metrics.clone(),
            clock: state.clock.clone(),
            pauses: Default::default(),
            target_policy: state.cfg.target_policy(),
            tz: state.cfg.notify_tz(),
        },
        state.outbox_wake.clone(),
        state.clock.clone(),
    );
    let retention = crate::tasks::retention::spawn_retention(
        state.pool.clone(),
        crate::tasks::retention::RetentionConfig {
            flips_kept: state.cfg.flips_kept_per_check,
            interval: Duration::from_secs(state.cfg.retention_interval_secs),
        },
        state.clock.clone(),
        state.registry.clone(),
        state.auth_failures.clone(),
    );
    let router = http::router(state.clone());
    let background = Background {
        writer: Some(writer),
        others: vec![
            ("scheduler", Some(scheduler_task)),
            ("dispatcher", Some(dispatcher)),
            ("retention", Some(retention)),
        ],
        _paused_rx: paused_rx,
        drain,
        _lock: lock,
    };
    Ok((router, state, background))
}

/// Resolves when the process receives Ctrl-C or SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutdown requested");
}

/// How long `shutdown` waits for the writer thread. The writer's own
/// give-up budget (`writer::SHUTDOWN_RETRY_BUDGET`) must stay below this,
/// or this timeout would fire first and leave the database open.
pub(crate) const WRITER_JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const _: () = assert!(
    crate::tasks::writer::SHUTDOWN_RETRY_BUDGET.as_millis() < WRITER_JOIN_TIMEOUT.as_millis(),
    "the writer's shutdown retry budget must be below the join timeout"
);

/// Run ferroping until Ctrl-C / SIGTERM.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    crate::init_tracing(cfg.log_format);
    crate::install_crypto_provider();
    // Validate the listen settings before touching the database.
    let mode = crate::http::server::ListenMode::from_config(&cfg)?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "starting ferroping");
    // `Config`'s Debug impl redacts every secret, so this is safe to log.
    tracing::debug!(config = ?cfg, "effective configuration");
    for w in cfg.warnings() {
        tracing::warn!("{w}");
    }
    let redirect = cfg
        .http_redirect_listen
        .as_deref()
        .map(|a| {
            let addr = a
                .parse::<SocketAddr>()
                .with_context(|| format!("invalid http_redirect_listen {a}"))?;
            crate::http::server::Redirect::new(addr, &cfg.base_url)
        })
        .transpose()?;
    let (router, state, background) = build(cfg, Arc::new(SystemClock)).await?;
    run_until(router, state, background, mode, redirect, shutdown_signal()).await
}

/// Serve until `stop` resolves or a background task ends, then shut down in
/// order. Returns an error if a background task ended on its own, so the
/// process exits non-zero and its service manager restarts it.
pub async fn run_until(
    router: Router,
    state: AppState,
    mut background: Background,
    mode: crate::http::server::ListenMode,
    redirect: Option<crate::http::server::Redirect>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let (died_tx, died_rx) = tokio::sync::oneshot::channel::<()>();
    let stop = async move {
        tokio::select! {
            _ = stop => {}
            _ = died_rx => {}
        }
    };
    let max_connections = state.cfg.max_connections;
    // Build time already counted as an impairment, but binding (or loading
    // TLS files) can be slow: restart the hold from when pings can arrive.
    let (metrics, clock) = (state.metrics.clone(), state.clock.clone());
    let on_listening = move || metrics.start_episode(clock.now());
    let server =
        crate::http::server::serve(router, mode, redirect, max_connections, stop, on_listening);
    tokio::pin!(server);
    let mut died = None;
    let served = tokio::select! {
        r = &mut server => r,
        (name, how) = background.first_exit() => {
            match &how {
                Err(e) if e.is_panic() => tracing::error!(task = name, "background task panicked; shutting down"),
                _ => tracing::error!(task = name, "background task stopped unexpectedly; shutting down"),
            }
            died = Some(name);
            let _ = died_tx.send(());
            server.await
        }
    };
    background.shutdown(state).await;
    served?;
    match died {
        Some(name) => anyhow::bail!("background task `{name}` stopped unexpectedly"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::server::ListenMode;

    async fn test_app(dir: &tempfile::TempDir) -> (Router, AppState, Background) {
        test_app_with(dir, |_| {}).await
    }

    async fn test_app_with(
        dir: &tempfile::TempDir,
        f: impl FnOnce(&mut Config),
    ) -> (Router, AppState, Background) {
        crate::install_crypto_provider();
        let mut cfg = Config::from_figment(Config::figment_defaults()).unwrap();
        cfg.data_dir = dir.path().to_path_buf();
        f(&mut cfg);
        build(cfg, Arc::new(SystemClock)).await.unwrap()
    }

    /// A check in the database, and a ping event for it as the handler would queue it.
    async fn check_and_ping(pool: &SqlitePool) -> (crate::domain::model::Check, WriteEvent) {
        let c = crate::domain::model::Check::new(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "c",
            crate::domain::schedule::period_secs(300),
            chrono::Duration::seconds(60),
            chrono::Utc::now(),
        );
        db::checks::insert(pool, &c).await.unwrap();
        let ev = WriteEvent::Ping {
            record: crate::domain::state::PingRecord {
                check_id: c.id,
                n: 1,
                kind: crate::domain::model::PingKind::Success,
                rid: None,
                at: chrono::Utc::now(),
                method: "GET".into(),
                remote_addr: None,
                user_agent: None,
                body: String::new(),
                duration_ms: None,
            },
            snapshot: crate::domain::state::RuntimeSnapshot::from(&c),
            flip: None,
        };
        (c, ev)
    }

    /// Count pings in a database that ferroping has already closed.
    async fn pings_on_disk(dir: &tempfile::TempDir) -> i64 {
        let pool = db::connect(&dir.path().join("ferroping.db")).await.unwrap();
        let n = sqlx::query_scalar("SELECT COUNT(*) FROM pings")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        n
    }

    /// A clean stop folds the WAL back into the database file and truncates
    /// it, so a backup of `ferroping.db` alone is complete. Something else
    /// still holding a pool handle must not prevent that.
    #[tokio::test]
    async fn shutdown_leaves_an_empty_wal() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, background) = test_app(&dir).await;
        let pool = state.pool.clone();
        for _ in 0..20 {
            let (_c, ev) = check_and_ping(&pool).await;
            state.writer_tx.send(ev).await.unwrap();
        }
        let wal = dir.path().join("ferroping.db-wal");
        assert!(
            std::fs::metadata(&wal).unwrap().len() > 0,
            "the test needs a WAL"
        );
        drop(router);
        background.shutdown(state).await;
        // TRUNCATE leaves a 0-byte file; closing the last connection may also
        // delete it. Either is a clean WAL.
        match std::fs::metadata(&wal) {
            Ok(m) => assert_eq!(m.len(), 0, "WAL left with data after shutdown"),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        }
        assert!(pool.is_closed(), "shutdown closes the pool");
        drop(pool);
        assert_eq!(pings_on_disk(&dir).await, 20);
    }

    /// Shutdown must not wait for every `Sender` to be dropped: some other
    /// owner may keep one alive. The drain flag stops the writer, and what was
    /// already queued still reaches the database. Multi-thread, so the writer
    /// runs on its own thread with its own runtime, as in production.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writer_stops_on_drain_even_with_live_senders() {
        let dir = tempfile::tempdir().unwrap();
        // A long flush interval: the events are still queued or buffered,
        // not yet committed, when shutdown starts.
        let (router, state, background) =
            test_app_with(&dir, |cfg| cfg.writer_flush_ms = 60_000).await;
        let live_tx = state.writer_tx.clone();
        for _ in 0..25 {
            let (_c, ev) = check_and_ping(&state.pool).await;
            live_tx.send(ev).await.unwrap();
        }
        drop(router);
        let started = std::time::Instant::now();
        background.shutdown(state).await;
        assert!(
            // Far below the 10 s join timeout, yet loose enough for a busy
            // CI machine running two OS threads.
            started.elapsed() < Duration::from_secs(5),
            "shutdown took {:?}",
            started.elapsed()
        );
        assert!(live_tx.is_closed(), "the writer no longer accepts events");
        assert_eq!(pings_on_disk(&dir).await, 25, "queued events were written");
    }

    /// A client that sends headers and then stalls the body ("slow body"
    /// slowloris) gets a 408 once the body timeout passes, and its connection
    /// slot is freed. One slot only, so the follow-up request proves it.
    /// Covers the two bodies read before any authentication: `/ping` and the
    /// `/login` form.
    #[tokio::test]
    async fn stalled_request_body_is_cut_off() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let (router, state, _background) = test_app(&dir).await;
        let c = crate::domain::model::Check::new(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "c",
            crate::domain::schedule::period_secs(300),
            chrono::Duration::seconds(60),
            chrono::Utc::now(),
        );
        db::checks::insert(&state.pool, &c).await.unwrap();
        let key = c.ping_key;
        state.registry.insert(c);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::http::server::serve(
            router,
            ListenMode::Tcp(addr),
            None,
            1,
            async {
                let _ = stop_rx.await;
            },
            || {},
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;

        let stalled = [
            format!("POST /ping/{key} HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc"),
            "POST /login HTTP/1.1\r\nHost: x\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: 40\r\n\r\npassword="
                .to_string(),
        ];
        for head in stalled {
            let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
            slow.write_all(head.as_bytes()).await.unwrap();
            let mut out = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), slow.read_to_end(&mut out))
                .await
                .expect("a stalled body must be cut off")
                .unwrap();
            let out = String::from_utf8_lossy(&out);
            assert!(out.starts_with("HTTP/1.1 408"), "{head}: {out}");

            // The only slot is free again.
            let mut next = tokio::net::TcpStream::connect(addr).await.unwrap();
            next.write_all(b"GET /livez HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut out = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), next.read_to_end(&mut out))
                .await
                .expect("the slot was not freed")
                .unwrap();
            assert!(out.starts_with(b"HTTP/1.1 200"));
        }
        let _ = stop_tx.send(());
        server.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn data_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = tempfile::tempdir().unwrap();
        // A pre-existing wide-open DB file and key are tightened too.
        let pre = root.path().join("pre");
        std::fs::create_dir(&pre).unwrap();
        for name in ["ferroping.db", "secret.key"] {
            let f = pre.join(name);
            std::fs::write(&f, b"x").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
            db::tighten(&f, 0o600).unwrap();
            assert_eq!(mode(&f), 0o600, "{name}");
        }
        // An operator-made directory that is too open must be tightened.
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::install_crypto_provider();
        let mut cfg = Config::from_figment(Config::figment_defaults()).unwrap();
        cfg.data_dir = data.clone();
        let (_router, state, _background) = build(cfg, Arc::new(SystemClock)).await.unwrap();
        // One write so the -wal file exists.
        sqlx::query("CREATE TABLE IF NOT EXISTS perm_probe (x INTEGER)")
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join("ferroping.db")), 0o600);
        assert_eq!(mode(&data.join("ferroping.db-wal")), 0o600);

        // A directory that does not exist yet is created private.
        let fresh = root.path().join("a/b");
        db::ensure_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
    }

    /// Tightening something we do not own must warn and continue, not fail.
    #[cfg(unix)]
    #[test]
    fn tightening_a_directory_we_do_not_own_is_not_an_error() {
        use std::os::unix::fs::MetadataExt;
        // Never proceed when unsure: as root the chmod on "/" would succeed
        // and actually change it. A file we just created belongs to our
        // effective uid.
        //
        // Not `Command::new("id")`: a child process gets a copy of every open
        // file, including another test's `ferroping.lock`, and an flock lasts
        // until every copy is closed. That test then saw its own data_dir as
        // "already in use" when it restarted the app.
        let probe = tempfile::NamedTempFile::new().unwrap();
        let non_root = probe.as_file().metadata().is_ok_and(|m| m.uid() != 0);
        if !non_root {
            return;
        }
        db::ensure_private_dir(std::path::Path::new("/")).unwrap();
    }

    #[tokio::test]
    async fn a_second_instance_on_the_same_data_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, background) = test_app(&dir).await;
        let mut cfg = Config::from_figment(Config::figment_defaults()).unwrap();
        cfg.data_dir = dir.path().to_path_buf();
        let err = build(cfg, Arc::new(SystemClock))
            .await
            .err()
            .expect("must refuse");
        assert!(err.to_string().contains("another ferroping"), "{err}");

        // Once the first one has shut down, the directory is free again.
        drop(router);
        background.shutdown(state).await;
        let _again = test_app(&dir).await;
    }

    #[tokio::test]
    async fn app_starts_with_an_unreadable_check() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, background) = test_app(&dir).await;
        let c = crate::domain::model::Check::new(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "bad",
            crate::domain::schedule::period_secs(300),
            chrono::Duration::seconds(60),
            chrono::Utc::now(),
        );
        db::checks::insert(&state.pool, &c).await.unwrap();
        sqlx::query("UPDATE checks SET schedule_kind = 'cron', cron_expr = 'not a cron'")
            .execute(&state.pool)
            .await
            .unwrap();
        drop(router);
        background.shutdown(state).await;

        let (_router, state, _background) = test_app(&dir).await;
        let n = state
            .metrics
            .checks_unreadable
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(n, 1);
        assert_eq!(state.registry.len(), 0);
    }

    #[tokio::test]
    async fn first_exit_reports_a_panicked_task() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, mut background) = test_app(&dir).await;
        drop(router);
        background
            .others
            .push(("doomed", Some(tokio::spawn(async { panic!("boom") }))));
        let (name, how) = background.first_exit().await;
        assert_eq!(name, "doomed");
        assert!(how.unwrap_err().is_panic());
        background.shutdown(state).await; // must not poll the finished handle again
    }

    /// The restart hold starts when the server can actually be reached, not
    /// when the state was built: a slow bind must not eat the hold.
    #[tokio::test]
    async fn listening_starts_a_new_impairment_episode() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, background) = test_app(&dir).await;
        let built = state.metrics.impairment();
        assert!(built.since > chrono::DateTime::<chrono::Utc>::default());
        tokio::time::sleep(Duration::from_millis(20)).await; // a "slow bind"
        let metrics = state.metrics.clone();
        let mode = ListenMode::Tcp("127.0.0.1:0".parse().unwrap());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = stop_rx.await;
        };
        let server = tokio::spawn(run_until(router, state, background, mode, None, stop));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while metrics.impairment().since == built.since {
            assert!(tokio::time::Instant::now() < deadline, "no mark at listen");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let listening = metrics.impairment();
        assert!(listening.since >= built.since + chrono::Duration::milliseconds(20));
        assert_eq!(listening.at, listening.since);
        stop_tx.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    /// A background task that dies must stop the server and make `run` fail,
    /// instead of leaving a process that answers HTTP but monitors nothing.
    #[tokio::test]
    async fn a_dead_background_task_stops_the_server_with_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (router, state, mut background) = test_app(&dir).await;
        background
            .others
            .push(("doomed", Some(tokio::spawn(async { panic!("boom") }))));
        let mode = ListenMode::Tcp("127.0.0.1:0".parse().unwrap());
        let never = std::future::pending::<()>();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            run_until(router, state, background, mode, None, never),
        )
        .await
        .expect("server should stop on its own");
        let err = res.unwrap_err().to_string();
        assert!(err.contains("doomed"), "{err}");
    }
}
