//! Application wiring: builds shared state, spawns background tasks and serves HTTP.

use crate::config::Config;

/// Run ferroping until Ctrl-C / SIGTERM.
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    crate::init_tracing(cfg.log_format);
    crate::install_crypto_provider();
    tracing::info!("ferroping starting (not yet implemented)");
    Ok(())
}
