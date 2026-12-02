//! The `ferroping` binary: parses the command line, loads the configuration
//! and hands over to the library (`ferroping::app::run`). All real work lives in
//! the library crate so integration tests can start the app in-process.
//!
//! Subcommands: none (run the server), `check-config` (validate and print the
//! configuration) and `healthcheck` (probe a running server, for container
//! `HEALTHCHECK`s).
//!
//! Rust concepts shown here:
//! - `#[tokio::main]`: a macro that turns `async fn main` into a normal `main`
//!   that builds the multi-thread runtime and blocks on the future.
//! - `clap`'s derive macros: a struct and an enum describe the command line, and
//!   the parser is generated from them.
//! - `anyhow::Result` and `.context(..)`: an error type for the binary edge,
//!   where all we do with an error is print it.

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ferroping::config::Config;

/// Lightweight, high-throughput heartbeat monitor.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Path to a TOML config file. Env vars (FERROPING_*) override it.
    #[arg(long, short, env = "FERROPING_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Validate the configuration, print it (secrets redacted) and any warnings.
    CheckConfig,
    /// Probe a running server and exit 0 (healthy) or 1. For container HEALTHCHECKs.
    Healthcheck {
        /// Probe this http:// URL instead of the address from `listen`.
        #[arg(long)]
        url: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref()).context("failed to load configuration")?;
    match cli.command {
        Some(Command::CheckConfig) => {
            println!("{cfg:#?}");
            // One line per warning; exit 0 because the config is valid
            // (an invalid one already failed in `Config::load`, exit 1).
            for w in cfg.warnings() {
                println!("warning: {w}");
            }
            Ok(())
        }
        Some(Command::Healthcheck { url }) => {
            // Config only supplies `listen`; the DB is never opened.
            match ferroping::ops_client::run(&cfg, url.as_deref()).await {
                Ok(()) => Ok(()),
                Err(msg) => {
                    eprintln!("healthcheck failed: {msg}");
                    std::process::exit(1);
                }
            }
        }
        None => ferroping::app::run(cfg).await,
    }
}
