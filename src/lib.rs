//! ferroping — a lightweight, high-throughput heartbeat monitor.
//!
//! Suggested reading order for learning the code base: see `docs/architecture.md`.

pub mod app;
pub mod clock;
pub mod config;
pub mod db;
pub mod http;
pub mod metrics;
pub mod model;
pub mod notify;
pub mod ops_client;
pub mod retention;
pub mod schedule;
pub mod scheduler;
pub mod server;
pub mod service;
pub mod state;
pub mod writer;

use config::LogFormat;
use tracing_subscriber::EnvFilter;

/// Install structured logging. `RUST_LOG` controls the level (default `info`).
pub fn init_tracing(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    // `try_init` so calling twice (e.g. in tests) is harmless.
    let _ = match format {
        LogFormat::Pretty => builder.try_init(),
        LogFormat::Json => builder.json().try_init(),
    };
}

/// Select `ring` as the process-wide TLS crypto provider (used by reqwest and the
/// TLS listener). Safe to call more than once.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
