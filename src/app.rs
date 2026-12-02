//! Application wiring: builds shared state, spawns background tasks and serves HTTP.
//!
//! Rust concepts shown here:
//! - `#[derive(Clone)]` on a struct of `Arc`s: cloning `AppState` is cheap (it
//!   only bumps reference counts), so every request handler gets its own copy.
//! - Graceful shutdown: dropping every `Sender` closes the channel, which makes
//!   the writer drain what is left and exit.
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
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use crate::clock::{Clock, SystemClock};
use crate::config::Config;
use crate::metrics::Metrics;
use crate::notify::dispatcher::{Dispatcher, spawn_dispatcher};
use crate::scheduler::{SchedulerHandle, spawn_scheduler};
use crate::state::Registry;
use crate::writer::{WriteEvent, WriterConfig, spawn_writer};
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
    /// Bumped at logout; a session cookie is valid only for the epoch it was
    /// issued in. Persisted in `settings` so a restart does not revive sessions.
    /// `base_url` reduced to `scheme://host:port`, computed once for the
    /// same-origin check.
    pub base_origin: Arc<str>,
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

    /// Stop background tasks and let the writer flush everything queued.
    /// Call after the HTTP server has stopped.
    pub async fn shutdown(self, state: AppState) {
        let others: Vec<_> = self.others.into_iter().filter_map(|(_, h)| h).collect();
        for h in &others {
            h.abort();
        }
        for h in others {
            let _ = h.await;
        }
        drop(state); // drops our Sender; the scheduler's went with its task
        let Some(writer) = self.writer else {
            return; // already ended (and reported by `first_exit`)
        };
        match tokio::time::timeout(Duration::from_secs(10), writer).await {
            Ok(_) => tracing::info!("writer flushed"),
            Err(_) => tracing::warn!("writer did not finish within 10s"),
        }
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
    // loudly and keep going (`/readyz` will show the degraded state).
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
    let (writer, paused_rx) = match mode {
        WriterMode::Normal => (
            spawn_writer(
                pool.clone(),
                writer_rx,
                WriterConfig {
                    batch_max: cfg.writer_batch_max,
                    flush_interval: Duration::from_millis(cfg.writer_flush_ms),
                },
                outbox_wake.clone(),
                metrics.clone(),
                clock.clone(),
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
        if let Some(d) = crate::schedule::deadline(&c) {
            scheduler.schedule(c.id, d);
        }
    }

    // Notification client: no proxy, a DNS resolver that drops blocked
    // addresses and a redirect policy that checks every hop (`notify::target`).
    let http_client = crate::notify::target::client_builder(cfg.target_policy())
        .user_agent(concat!("ferroping/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .context("building HTTP client")?;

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
        },
        state.outbox_wake.clone(),
        state.clock.clone(),
    );
    let retention = crate::retention::spawn_retention(
        state.pool.clone(),
        crate::retention::RetentionConfig {
            pings_kept: state.cfg.pings_kept_per_check,
            flips_kept: state.cfg.flips_kept_per_check,
            interval: Duration::from_secs(state.cfg.retention_interval_secs.max(1)),
        },
        state.clock.clone(),
        state.registry.clone(),
        state.metrics.clone(),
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

/// Run ferroping until Ctrl-C / SIGTERM.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    crate::init_tracing(cfg.log_format);
    crate::install_crypto_provider();
    // Validate the listen settings before touching the database.
    let mode = crate::server::ListenMode::from_config(&cfg)?;
    if cookies_not_secure(&cfg, &mode) {
        tracing::warn!(
            base_url = %cfg.base_url,
            listen = %cfg.listen,
            "base_url is http:// but ferroping is reachable beyond this machine: \
             session cookies will not be marked Secure. Put it behind HTTPS and set an https:// base_url"
        );
    }
    let redirect = cfg
        .http_redirect_listen
        .as_deref()
        .map(|a| {
            a.parse::<SocketAddr>()
                .with_context(|| format!("invalid http_redirect_listen {a}"))
        })
        .transpose()?;
    let (router, state, background) = build(cfg, Arc::new(SystemClock)).await?;
    run_until(router, state, background, mode, redirect, shutdown_signal()).await
}

/// True when the dashboard is likely exposed over plain HTTP: an `http://` base_url
/// with a listener that is neither loopback nor a unix socket (which a local proxy
/// usually fronts). Pure, so it is unit-tested without starting a server.
fn cookies_not_secure(cfg: &Config, mode: &crate::server::ListenMode) -> bool {
    use crate::server::ListenMode;
    let local = match mode {
        ListenMode::Unix(_) => true,
        ListenMode::Tcp(a)
        | ListenMode::TlsFiles { addr: a, .. }
        | ListenMode::Acme { addr: a, .. } => a.ip().is_loopback(),
    };
    !cfg.is_https() && !local
}

/// Serve until `stop` resolves or a background task ends, then shut down in
/// order. Returns an error if a background task ended on its own, so the
/// process exits non-zero and its service manager restarts it.
pub async fn run_until(
    router: Router,
    state: AppState,
    mut background: Background,
    mode: crate::server::ListenMode,
    redirect: Option<SocketAddr>,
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
    let server = crate::server::serve(router, mode, redirect, max_connections, stop, on_listening);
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
    use crate::server::ListenMode;

    #[test]
    fn warns_only_for_plain_http_on_a_public_listener() {
        let cfg = |base: &str, listen: &str| Config {
            base_url: base.into(),
            listen: listen.into(),
            ..Config::default()
        };
        let check = |base: &str, listen: &str| {
            let c = cfg(base, listen);
            cookies_not_secure(&c, &ListenMode::from_config(&c).unwrap())
        };
        assert!(check("http://example.com", "0.0.0.0:8000"));
        assert!(!check("https://example.com", "0.0.0.0:8000"));
        assert!(!check("http://127.0.0.1:8000", "127.0.0.1:8000"));
        assert!(!check("http://example.com", "unix:/run/ferroping.sock"));
    }

    async fn test_app(dir: &tempfile::TempDir) -> (Router, AppState, Background) {
        crate::install_crypto_provider();
        let mut cfg = Config::from_figment(Config::figment_defaults()).unwrap();
        cfg.data_dir = dir.path().to_path_buf();
        build(cfg, Arc::new(SystemClock)).await.unwrap()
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
        // Never proceed when unsure: as root the chmod on "/" would succeed
        // and actually change it. Ask the OS for the effective uid.
        let uid = std::process::Command::new("id").arg("-u").output();
        let non_root = matches!(
            &uid,
            Ok(o) if o.status.success()
                && std::str::from_utf8(&o.stdout)
                    .ok()
                    .and_then(|t| t.trim().parse::<u32>().ok())
                    .is_some_and(|n| n != 0)
        );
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
        let c = crate::model::Check::new(
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            "bad",
            crate::schedule::period_secs(300),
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
        drop(router); // holds a writer Sender; the writer only exits once all are gone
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
