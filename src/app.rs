//! Application wiring: builds shared state, spawns background tasks and serves HTTP.
//!
//! Rust concepts shown here:
//! - `#[derive(Clone)]` on a struct of `Arc`s: cloning `AppState` is cheap (it
//!   only bumps reference counts), so every request handler gets its own copy.
//! - Graceful shutdown: dropping every `Sender` closes the channel, which makes
//!   the writer drain what is left and exit.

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
}

/// Test hook: `Paused` keeps the writer queue but never drains it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterMode {
    Normal,
    Paused,
}

/// Background tasks owned by the application.
pub struct Background {
    writer: JoinHandle<()>,
    others: Vec<JoinHandle<()>>,
    _paused_rx: Option<mpsc::Receiver<WriteEvent>>,
}

impl Background {
    /// Stop background tasks and let the writer flush everything queued.
    /// Call after the HTTP server has stopped.
    pub async fn shutdown(self, state: AppState) {
        for h in &self.others {
            h.abort();
        }
        for h in self.others {
            let _ = h.await;
        }
        drop(state); // drops our Sender; the scheduler's went with its task
        match tokio::time::timeout(Duration::from_secs(10), self.writer).await {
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

pub async fn build_with(
    cfg: Config,
    clock: Arc<dyn Clock>,
    mode: WriterMode,
) -> anyhow::Result<(Router, AppState, Background)> {
    let pool = db::connect_tuned(&cfg.database_path(), cfg.sqlite_cache_mb)
        .await
        .with_context(|| format!("opening database {}", cfg.database_path().display()))?;

    let registry = Arc::new(Registry::new());
    for check in db::checks::load_all(&pool).await? {
        registry.insert(check);
    }
    tracing::info!(checks = registry.len(), "loaded checks");

    let metrics = Arc::new(Metrics::default());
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
            ),
            None,
        ),
        WriterMode::Paused => (tokio::spawn(async {}), Some(writer_rx)),
    };

    let (scheduler, scheduler_task) =
        spawn_scheduler(registry.clone(), writer_tx.clone(), clock.clone());
    for c in registry.list() {
        if let Some(d) = crate::schedule::deadline(&c) {
            scheduler.schedule(c.id, d);
        }
    }

    let http_client = reqwest::Client::builder()
        .user_agent(concat!("ferroping/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .build()
        .context("building HTTP client")?;

    let cookie_key = crate::http::dashboard::auth::load_or_create_key(&cfg)?;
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
    };
    let dispatcher = spawn_dispatcher(
        Dispatcher {
            pool: state.pool.clone(),
            http: state.http.clone(),
            base_url: state.cfg.base().to_string(),
            metrics: state.metrics.clone(),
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
    );
    let router = http::router(state.clone());
    let background = Background {
        writer,
        others: vec![scheduler_task, dispatcher, retention],
        _paused_rx: paused_rx,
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
    let redirect = cfg
        .http_redirect_listen
        .as_deref()
        .map(|a| {
            a.parse::<SocketAddr>()
                .with_context(|| format!("invalid http_redirect_listen {a}"))
        })
        .transpose()?;
    let (router, state, background) = build(cfg, Arc::new(SystemClock)).await?;
    crate::server::serve(router, mode, redirect, shutdown_signal()).await?;
    background.shutdown(state).await;
    Ok(())
}
