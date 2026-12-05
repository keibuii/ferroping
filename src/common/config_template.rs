//! The files `ferroping init-config` writes: the config file (every key, set
//! to the built-in default, with a comment saying what it does) and, on
//! request, an env file with freshly generated secrets.
//!
//! The values are not typed into the text: they are formatted from
//! [`Config::default`], so the file always shows the defaults of the binary that
//! wrote it. Two tests keep it honest: the file alone parses back to exactly
//! `Config::default()`, and every field of `Config` appears in it.
//!
//! Rust concepts shown here:
//! - `format!` with inline named arguments (`{listen}`) captured from local
//!   variables, and `{{ }}` for a literal brace.
//! - Destructuring a struct with `let Config { .. } = ...`, so each field
//!   becomes a local variable.

use super::config::Config;

/// A TOML basic string: quotes around, `\` and `"` escaped.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The commented default config file.
pub fn default_toml() -> String {
    let d = Config::default();
    let listen = quoted(&d.listen);
    let data_dir = quoted(&d.data_dir.to_string_lossy());
    let base_url = quoted(&d.base_url);
    let log_format = match d.log_format {
        super::config::LogFormat::Pretty => "\"pretty\"",
        super::config::LogFormat::Json => "\"json\"",
    };
    let list = |items: Vec<String>| {
        let inner: Vec<String> = items.iter().map(|s| quoted(s)).collect();
        format!("[{}]", inner.join(", "))
    };
    let trusted_proxies = list(d.trusted_proxies.iter().map(|n| n.to_string()).collect());
    let acme_domains = list(d.acme_domains.clone());
    let Config {
        ping_body_limit,
        writer_batch_max,
        writer_flush_ms,
        writer_queue_capacity,
        writer_queue_bytes,
        pings_kept_per_check,
        flips_kept_per_check,
        retention_interval_secs,
        sqlite_cache_mb,
        writer_cache_mb,
        acme_staging,
        max_connections,
        metrics_enabled,
        allow_private_targets,
        notify_timezone,
        ..
    } = d;
    let notify_timezone = quoted(&notify_timezone);
    let queue_mib = writer_queue_bytes / (1024 * 1024);

    format!(
        r#"# ferroping configuration, written by `ferroping init-config`.
#
# Every key is set to the built-in default of the version that wrote this file.
# Change what you need. A key you delete falls back to the built-in default,
# which may change in a later version; a key you keep stays as written.
# Keys commented out are unset by default.
#
# Use it with `ferroping --config <this file>` (or FERROPING_CONFIG=<this file>).
# Environment variables override it: FERROPING_<KEY IN CAPITALS>, for example
# FERROPING_ADMIN_PASSWORD, so secrets can stay out of this file.
# `ferroping check-config` validates the result and prints it, secrets masked.
# Log detail is set with RUST_LOG (for example RUST_LOG=ferroping=debug).

# --- Network ---

# Where to accept connections: "host:port" or "unix:/path/to.sock".
listen = {listen}
# Permission bits of a unix socket, in octal, for a proxy running as another
# user in ferroping's group. Anyone who can connect is trusted to set
# X-Forwarded-For, so never use 666 or 777. Only with a "unix:" listen.
# unix_socket_mode = "660"
# Public URL people and cron jobs use; ping URLs and alert links are built from
# it. It must match the address you open the dashboard at (forms from another
# origin get a 403).
base_url = {base_url}
# Proxies allowed to set the client IP through X-Forwarded-For / Forwarded,
# as IPs or CIDRs, for example ["127.0.0.1/32", "::1/128"].
trusted_proxies = {trusted_proxies}
# Most client connections open at once; more wait in the OS accept queue.
# Keep it below the process's file descriptor limit.
max_connections = {max_connections}

# --- Data ---

# The database, the secret key and ACME certificates. Set to mode 0700 at
# startup, so give ferroping a folder of its own.
data_dir = {data_dir}

# --- Access ---
# These are secrets: keep them out of this file and set them as environment
# variables (`ferroping init-config` writes them, generated, into an env
# file), so this file can be shared or kept in git.

# Dashboard password. Unset: nobody can log in to the dashboard.
# admin_password = "change-me"
# REST API bearer token. Unset: /api/v1 is off.
# api_key = "a-long-random-string"
# Base64, at least 64 bytes, for session cookies. Unset: a key is generated
# into <data_dir>/secret.key on first start.
# secret_key = ""

# --- HTTPS without a proxy (pick one, or neither when behind a proxy) ---

# Your own certificate files (PEM), both together:
# tls_cert = "/etc/ferroping/cert.pem"
# tls_key = "/etc/ferroping/key.pem"
# Or certificates from Let's Encrypt for these domains (needs port 443
# reachable from the internet, so listen = "0.0.0.0:443"):
acme_domains = {acme_domains}
# acme_email = "you@example.com"
# Let's Encrypt's staging server, for trying it out.
acme_staging = {acme_staging}
# With HTTPS on, also listen here and redirect every request to base_url
# (which must then be https://).
# http_redirect_listen = "0.0.0.0:80"

# --- Pings and history ---

# Bytes of a ping body that are stored (more is cut off; at most 1 MiB is kept).
ping_body_limit = {ping_body_limit}
# Pings kept per check, 1 to 10000. The writer trims each check to it at every
# merge of staged pings (every 10 batches).
pings_kept_per_check = {pings_kept_per_check}
# Status changes (up/down) kept per check, 1 to 10000.
flips_kept_per_check = {flips_kept_per_check}
# How often old status changes, sent/failed alerts older than 7 days and old
# login-limiter rows are trimmed, in seconds (1 to 604800, 7 days).
retention_interval_secs = {retention_interval_secs}

# --- The writer (all above 0) ---

# Events per transaction.
writer_batch_max = {writer_batch_max}
# Longest a ping waits before it is written, in milliseconds.
writer_flush_ms = {writer_flush_ms}
# Pings that may wait to be written; beyond it pings get 503.
writer_queue_capacity = {writer_queue_capacity}
# Body bytes that may wait to be written ({queue_mib} MiB); beyond it pings get
# 503. At least ping_body_limit.
writer_queue_bytes = {writer_queue_bytes}

# --- SQLite page cache, in MiB (at most 4096 each) ---
# A cache fills only as pages are read: these are ceilings on memory, not
# memory taken at startup. Memory, worst case: about 600 B per check
# + writer_cache_mb + 8 x sqlite_cache_mb + writer_queue_bytes.

# Each of the 8 shared connections (API, dashboard, alerts, retention).
sqlite_cache_mb = {sqlite_cache_mb}
# The writer's own connection. The writer reads a page before it changes it,
# so this cache sets the write throughput once the database is full. Raise it
# if you run many checks; lower it first to save memory.
writer_cache_mb = {writer_cache_mb}

# --- Operations ---

# Serve Prometheus metrics at /metrics.
metrics_enabled = {metrics_enabled}
# Require "Authorization: Bearer <token>" on /metrics (must not be empty).
# A secret: better FERROPING_METRICS_TOKEN.
# metrics_token = "change-me"
# "pretty" for people reading a terminal, "json" for a log collector.
log_format = {log_format}

# --- Notifications ---

# Let notifications go to private addresses (loopback, 10/8, 172.16/12,
# 192.168/16, 100.64/10, fc00::/7, fe80::/10). Cloud metadata, 0.0.0.0,
# multicast and broadcast stay blocked either way.
allow_private_targets = {allow_private_targets}
# Time zone for the times in alert messages and on the dashboard (an IANA
# name such as "Asia/Ho_Chi_Minh"). Webhook JSON always carries UTC.
notify_timezone = {notify_timezone}
"#
    )
}

/// The env file with the secrets, given freshly generated values.
///
/// Values must be plain `[0-9a-f]` text: Docker's `--env-file` keeps quotes as
/// part of the value while systemd's `EnvironmentFile=` and a shell strip them,
/// so only a value that needs no quoting reads the same everywhere.
pub fn env_file(admin_password: &str, api_key: &str, metrics_token: &str) -> String {
    format!(
        r#"# ferroping secrets, written by `ferroping init-config`. Keep this file private
# (it was created with mode 0600) and out of git.
#
# ferroping does not read this file itself; load it with one of:
#   docker run --env-file <this file> ...
#   Docker Compose:  env_file: [<this file>]
#   systemd:         EnvironmentFile=<this file>
#   a shell:         set -a; . ./<this file>; set +a
# Variables set here override the config file.

# Dashboard password (the login form asks only for it).
FERROPING_ADMIN_PASSWORD={admin_password}
# REST API key: send it as "Authorization: Bearer <key>".
FERROPING_API_KEY={api_key}
# Uncomment to require "Authorization: Bearer <token>" on /metrics.
# FERROPING_METRICS_TOKEN={metrics_token}
# The session cookie key is generated into <data_dir>/secret.key on first start.
# Set FERROPING_SECRET_KEY (base64, at least 64 bytes) only to share one key
# between hosts.
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment::Figment;
    use figment::providers::{Format, Toml};

    /// The file alone, without the built-in defaults under it, gives exactly
    /// the defaults: no value in it is stale or mistyped.
    #[test]
    fn the_template_alone_parses_to_the_defaults() {
        let parsed = Config::from_figment(Figment::from(Toml::string(&default_toml())))
            .expect("the template parses and validates");
        // `Config` has no `PartialEq`; its Debug output covers every field
        // (secrets are unset here, so nothing is masked).
        assert_eq!(format!("{parsed:#?}"), format!("{:#?}", Config::default()));
    }

    /// Every field of `Config` is in the file, set or commented out. The field
    /// names come from the Debug impl, which lists every field (it destructures
    /// `Config` without `..`, so a new field cannot be left out of it).
    #[test]
    fn the_template_mentions_every_field() {
        let text = default_toml();
        let debug = format!("{:#?}", Config::default());
        let fields: Vec<&str> = debug
            .lines()
            .filter_map(|l| l.strip_prefix("    "))
            .filter(|l| !l.starts_with(' '))
            .filter_map(|l| l.split_once(':').map(|(name, _)| name))
            .collect();
        assert!(fields.len() > 20, "found only {fields:?}");
        for f in fields {
            let set = format!("\n{f} = ");
            let commented = format!("\n# {f} = ");
            assert!(
                text.contains(&set) || text.contains(&commented),
                "`{f}` is missing from the template"
            );
        }
    }

    /// The env file, loaded as environment variables over the template, gives
    /// a valid config with those secrets; only `FERROPING_*` keys and values
    /// that need no quoting.
    #[test]
    #[allow(clippy::result_large_err)] // figment::Jail's closure signature
    fn the_env_file_loads_over_the_template() {
        let text = env_file("pw0123", "abc456", "def789");
        figment::Jail::expect_with(|jail| {
            for line in text
                .lines()
                .filter(|l| !l.starts_with('#') && !l.is_empty())
            {
                let (key, value) = line.split_once('=').expect("KEY=VALUE");
                assert!(key.starts_with("FERROPING_"), "{key}");
                assert!(value.chars().all(|c| c.is_ascii_alphanumeric()), "{value}");
                jail.set_env(key, value);
            }
            let cfg = Config::from_figment(
                Figment::from(Toml::string(&default_toml()))
                    .merge(figment::providers::Env::prefixed("FERROPING_")),
            )
            .expect("valid");
            assert_eq!(cfg.admin_password.as_deref(), Some("pw0123"));
            assert_eq!(cfg.api_key.as_deref(), Some("abc456"));
            assert_eq!(cfg.metrics_token, None, "commented out");
            Ok(())
        });
    }

    /// `examples/ferroping.env.example` names every variable the generated
    /// env file sets, so the two cannot drift apart.
    #[test]
    fn the_env_example_has_every_generated_variable() {
        let example = include_str!("../../examples/ferroping.env.example");
        let generated = env_file("a", "b", "c");
        for line in generated.lines() {
            let line = line.trim_start_matches("# ");
            if let Some((key, _)) = line.split_once('=')
                && key.starts_with("FERROPING_")
            {
                assert!(
                    example.contains(&format!("{key}=")),
                    "{key} missing from the example"
                );
            }
        }
    }

    #[test]
    fn quoting_escapes_backslashes_and_quotes() {
        assert_eq!(quoted(r#"C:\a "b""#), r#""C:\\a \"b\"""#);
    }
}
