//! The `ferroping` binary: parses the command line, loads the configuration
//! and hands over to the library (`ferroping::app::run`). All real work lives in
//! the library crate so integration tests can start the app in-process.
//!
//! Subcommands: none (run the server), `check-config` (validate and print the
//! configuration), `init-config` (write `ferroping.toml` with the defaults,
//! commented, and `ferroping.env` with generated secrets),
//! `healthcheck` (probe a running server, for container
//! `HEALTHCHECK`s) and `backup <DEST>` (copy the database, even while the
//! server runs).
//!
//! Rust concepts shown here:
//! - `#[tokio::main]`: a macro that turns `async fn main` into a normal `main`
//!   that builds the multi-thread runtime and blocks on the future.
//! - `clap`'s derive macros: a struct and an enum describe the command line, and
//!   the parser is generated from them.
//! - `anyhow::Result` and `.context(..)`: an error type for the binary edge,
//!   where all we do with an error is print it.
//! - `OpenOptions::create_new`: create a file only if it does not exist yet,
//!   in one step, so an existing file is never overwritten.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use ferroping::common::config::Config;
use ferroping::common::config_template;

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
    /// Write a config file with every key set to its default and explained, to
    /// PATH (which must not exist) or to standard output. Edit it, then run with
    /// `--config PATH`.
    InitConfig {
        /// Where to write the config file (mode 0600, must not exist).
        #[arg(default_value = "ferroping.toml")]
        path: PathBuf,
        /// Where to write the env file with a generated dashboard password and
        /// API key (mode 0600, must not exist), for `docker --env-file`, Compose
        /// `env_file` or systemd `EnvironmentFile`.
        #[arg(long, value_name = "PATH", default_value = "ferroping.env")]
        env_file: PathBuf,
        /// Print the config file to standard output and write nothing (no
        /// secrets are generated). For the Docker image, which cannot write files.
        #[arg(long, conflicts_with_all = ["path", "env_file"])]
        stdout: bool,
    },
    /// Probe a running server and exit 0 (healthy) or 1. For container HEALTHCHECKs.
    Healthcheck {
        /// Probe this http:// URL instead of the address from `listen`.
        #[arg(long)]
        url: Option<String>,
    },
    /// Write a consistent copy of the database to DEST (a file that must not exist).
    /// Safe while the server runs. Also copy `secret.key` and `acme/` yourself.
    Backup {
        /// Where to write the copy; created with mode 0600.
        dest: PathBuf,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Before loading the configuration: writing the defaults must work even
    // when the current file or environment is broken.
    if let Some(Command::InitConfig {
        path,
        env_file,
        stdout,
    }) = &cli.command
    {
        if *stdout {
            print!("{}", config_template::default_toml());
            return Ok(());
        }
        return init_config(path, env_file);
    }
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
            match ferroping::http::ops_client::run(&cfg, url.as_deref()).await {
                Ok(()) => Ok(()),
                Err(msg) => {
                    eprintln!("healthcheck failed: {msg}");
                    std::process::exit(1);
                }
            }
        }
        Some(Command::Backup { dest }) => {
            // Never migrates, never creates the data dir or takes its lock:
            // the server may be running, possibly an older version.
            let result = async {
                let pool = ferroping::db::open_existing(&cfg.database_path()).await?;
                ferroping::db::backup_to(&pool, &dest).await
            }
            .await;
            match result {
                Ok(()) => {
                    println!("backup written to {}", dest.display());
                    Ok(())
                }
                Err(e) => {
                    eprintln!("backup failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Some(Command::InitConfig { .. }) => unreachable!("handled before loading the config"),
        None => ferroping::app::run(cfg).await,
    }
}

/// Write the default config file to `path` and the env file with generated
/// secrets to `env_path`. Neither may exist yet; both are checked before
/// either is written.
fn init_config(path: &Path, env_path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path != env_path,
        "the config file and the env file must differ"
    );
    for p in [path, env_path] {
        anyhow::ensure!(
            !p.exists(),
            "{} already exists (an existing file is never overwritten)",
            p.display()
        );
    }
    write_private(path, &config_template::default_toml())?;
    // 122 random bits per UUID v4, from the OS's random source.
    let hex = || uuid::Uuid::new_v4().simple().to_string();
    let env = config_template::env_file(&hex(), &format!("{}{}", hex(), hex()), &hex());
    write_private(env_path, &env)?;
    // The secrets are not printed: the output may end up in a log.
    println!(
        "wrote {} (settings) and {} (generated dashboard password and API key)",
        path.display(),
        env_path.display()
    );
    // `.` looks a name without a slash up in PATH, so say `./name`.
    let sourced = if env_path.components().count() == 1 {
        Path::new(".").join(env_path)
    } else {
        env_path.to_path_buf()
    };
    println!(
        "run: set -a; . {}; set +a; ferroping --config {}",
        sourced.display(),
        path.display()
    );
    Ok(())
}

/// Create `path` with mode 0600 (owner only) and write `text`; never
/// overwrites an existing file.
fn write_private(path: &Path, text: &str) -> anyhow::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path).with_context(|| {
        format!(
            "cannot create {} (an existing file is never overwritten)",
            path.display()
        )
    })?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))
}
