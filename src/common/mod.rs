//! Pieces every layer uses: the configuration, the clock and the metrics.
//!
//! - `config`: the runtime configuration (defaults, TOML file, `FERROPING_*`
//!   environment variables).
//! - `config_template`: the commented default config file `init-config` writes.
//! - `clock`: the time source, real in production and fake in tests.
//! - `metrics`: the process counters, exported at `/metrics`.
//!
//! They sit apart from `domain`, `tasks` and `http` because all of those use
//! them, and they use none of those.
//!
//! Rust concepts shown here:
//! - A directory module that only groups its children: no code of its own,
//!   just `pub mod` lines.

pub mod clock;
pub mod config;
pub mod config_template;
pub mod metrics;
