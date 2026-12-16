//! ferroping — a lightweight, high-throughput heartbeat monitor.
//!
//! Suggested reading order for learning the code base: see `docs/architecture.md`.
//!
//! This file only declares the modules and two process-wide set-up helpers.
//! The binary in `main.rs` and the integration tests both use it.
//!
//! - `domain`: checks, schedules, status transitions and the in-memory
//!   registry; no database or HTTP.
//! - `tasks`: the background tasks (`writer`, the only code that writes to
//!   SQLite; `scheduler`; `retention`).
//! - `http`: the listeners (`http::server`) and every route.
//! - `service`: the operations shared by the REST API and the dashboard.
//! - `db`, `notify`: SQLite access, and alerts with their dispatcher.
//! - `common`: the configuration, clock and metrics that every layer uses.
//! - `app`: wires all of it together; start reading there.
//!
//! Rust concepts shown here:
//! - A library crate next to a binary crate: `pub mod` makes a module part of
//!   the public API, which is also what `tests/*.rs` can reach.
//! - `Result` ignored on purpose with `let _ =` where a second call is harmless
//!   (`init_tracing`, `install_crypto_provider`).

pub mod app;
pub mod common;
pub mod db;
pub mod domain;
pub mod http;
pub mod notify;
pub mod service;
pub mod tasks;

use common::config::LogFormat;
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

/// Select `aws-lc-rs` as the process-wide TLS crypto provider (used by reqwest and
/// the TLS listener). rustls deprecated its `ring` provider because `ring` has no
/// post-quantum key exchange. Safe to call more than once.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
