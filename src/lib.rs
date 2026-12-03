//! ferroping — a lightweight, high-throughput heartbeat monitor.
//!
//! Suggested reading order for learning the code base: see `docs/architecture.md`.
//!
//! This file only declares the modules (one per concern: `http` for the
//! routes, `state` for the in-memory registry, `writer` for the only code that
//! writes to SQLite, `scheduler`, `notify`, `retention`, `db`, `service` for
//! logic shared by the API and the dashboard, ...) and two process-wide
//! set-up helpers. The binary in `main.rs` and the integration tests both use it.
//!
//! Rust concepts shown here:
//! - A library crate next to a binary crate: `pub mod` makes a module part of
//!   the public API, which is also what `tests/*.rs` can reach.
//! - `Result` ignored on purpose with `let _ =` where a second call is harmless
//!   (`init_tracing`, `install_crypto_provider`).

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
    // Colour codes only on a terminal: under systemd or Docker, stdout is a
    // pipe and the escape sequences would end up as noise in journald/logs.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi);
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
