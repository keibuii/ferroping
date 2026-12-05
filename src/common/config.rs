//! Runtime configuration.
//!
//! Values are merged in this order (later wins): built-in defaults → optional TOML
//! file (`--config path`) → environment variables prefixed with `FERROPING_`.
//!
//! Rust concepts shown here:
//! - `serde::Deserialize` derive: turning untyped input into a typed struct.
//! - `#[serde(deserialize_with = ...)]`: custom parsing for one field
//!   (comma-separated lists in env vars).
//! - A hand-written `Debug` impl so secrets never end up in logs.

use std::fmt;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::{Env, Format, Serialized, Toml};
use ipnet::IpNet;
use serde::{Deserialize, Deserializer, Serialize};

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Pretty,
    Json,
}

/// Error returned when the configuration cannot be loaded or is invalid.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error(transparent)]
    Figment(#[from] Box<figment::Error>),
}

impl From<figment::Error> for ConfigError {
    fn from(e: figment::Error) -> Self {
        ConfigError::Figment(Box::new(e))
    }
}

/// All settings of a ferroping instance. See README for the meaning of each field.
#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    /// `host:port` or `unix:/path/to.sock`.
    pub listen: String,
    /// Permission bits for the unix socket file, in octal (`"660"`), set right
    /// after it is created. Unset: whatever the process umask gives. Only valid
    /// with a `unix:` listener. Read it through [`Config::socket_mode`].
    #[serde(default, deserialize_with = "octal_text")]
    pub unix_socket_mode: Option<String>,
    pub data_dir: PathBuf,
    /// Public URL used to build ping URLs and links (never derived from `listen`).
    pub base_url: String,
    pub admin_password: Option<String>,
    pub api_key: Option<String>,
    /// When set, `/metrics` requires `Authorization: Bearer <token>`.
    pub metrics_token: Option<String>,
    /// Base64 key (>= 64 bytes) for signing session cookies. Generated if absent.
    pub secret_key: Option<String>,
    /// Ping bodies are truncated to this many bytes.
    pub ping_body_limit: usize,
    pub writer_batch_max: usize,
    pub writer_flush_ms: u64,
    pub writer_queue_capacity: usize,
    /// Most body bytes that may wait in the writer queue at once. The event
    /// count alone would allow `writer_queue_capacity × ping_body_limit` bytes.
    pub writer_queue_bytes: usize,
    pub pings_kept_per_check: u32,
    pub flips_kept_per_check: u32,
    pub retention_interval_secs: u64,
    /// SQLite page cache of each shared pool connection (API, dashboard,
    /// alerts, retention), in MiB.
    pub sqlite_cache_mb: u32,
    /// SQLite page cache of the writer's own connection, in MiB. The writer
    /// is the one that touches pages all over a full database (the ping merge),
    /// so this is the cache that sets the write throughput with many checks.
    pub writer_cache_mb: u32,
    #[serde(deserialize_with = "list_or_csv")]
    pub trusted_proxies: Vec<IpNet>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    #[serde(deserialize_with = "list_or_csv")]
    pub acme_domains: Vec<String>,
    pub acme_email: Option<String>,
    pub acme_staging: bool,
    pub http_redirect_listen: Option<String>,
    /// Most connections open at once; more clients wait in the accept queue.
    pub max_connections: usize,
    pub metrics_enabled: bool,
    pub log_format: LogFormat,
    /// Let notifications go to private, loopback, link-local and CGNAT
    /// addresses. Off by default (SSRF guard); see `notify::target`.
    pub allow_private_targets: bool,
    /// IANA time zone for the times in alert messages and on the dashboard
    /// ("UTC", "Asia/Ho_Chi_Minh").
    /// Webhook JSON keeps its RFC 3339 UTC fields either way.
    pub notify_timezone: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:7464".into(),
            unix_socket_mode: None,
            data_dir: PathBuf::from("./data"),
            base_url: "http://127.0.0.1:7464".into(),
            admin_password: None,
            api_key: None,
            metrics_token: None,
            secret_key: None,
            ping_body_limit: 10_240,
            writer_batch_max: 5_000,
            writer_flush_ms: 150,
            writer_queue_capacity: 100_000,
            writer_queue_bytes: 64 * 1024 * 1024,
            pings_kept_per_check: 100,
            flips_kept_per_check: 100,
            retention_interval_secs: 300,
            sqlite_cache_mb: crate::db::DEFAULT_CACHE_MB,
            writer_cache_mb: crate::db::DEFAULT_WRITER_CACHE_MB,
            trusted_proxies: Vec::new(),
            tls_cert: None,
            tls_key: None,
            acme_domains: Vec::new(),
            acme_email: None,
            acme_staging: false,
            http_redirect_listen: None,
            max_connections: 10_000,
            metrics_enabled: true,
            log_format: LogFormat::Pretty,
            allow_private_targets: false,
            notify_timezone: "UTC".into(),
        }
    }
}

impl Config {
    /// A figment holding only the built-in defaults.
    pub fn figment_defaults() -> Figment {
        Figment::from(Serialized::defaults(Config::default()))
    }

    /// Load defaults ← TOML file (if any) ← `FERROPING_*` env vars.
    pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
        let mut f = Config::figment_defaults();
        if let Some(p) = path {
            if !p.exists() {
                return Err(ConfigError::Invalid(format!(
                    "config file not found: {}",
                    p.display()
                )));
            }
            f = f.merge(Toml::file(p));
        }
        f = f.merge(Env::prefixed("FERROPING_"));
        Config::from_figment(f)
    }

    pub fn from_figment(f: Figment) -> Result<Config, ConfigError> {
        let c: Config = f.extract()?;
        c.validate()?;
        Ok(c)
    }

    /// The unix socket's permission bits, if `unix_socket_mode` is set.
    /// `validate` has already checked that it parses.
    pub fn socket_mode(&self) -> Option<u32> {
        self.unix_socket_mode.as_deref().and_then(parse_octal_mode)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.notify_timezone.parse::<chrono_tz::Tz>().is_err() {
            return Err(ConfigError::Invalid(format!(
                "notify_timezone must be an IANA time zone such as \"UTC\" or \"Asia/Ho_Chi_Minh\", got {:?}",
                self.notify_timezone
            )));
        }
        if let Some(mode) = &self.unix_socket_mode {
            if parse_octal_mode(mode).is_none() {
                return Err(ConfigError::Invalid(format!(
                    "unix_socket_mode must be octal permission bits such as 660, got {mode:?}"
                )));
            }
            if !self.listen.starts_with("unix:") {
                return Err(ConfigError::Invalid(
                    "unix_socket_mode needs a unix: listen address".into(),
                ));
            }
        }
        if self.writer_queue_capacity == 0 || self.writer_batch_max == 0 {
            return Err(ConfigError::Invalid(
                "writer_queue_capacity and writer_batch_max must be > 0".into(),
            ));
        }
        if self.writer_queue_bytes == 0 {
            return Err(ConfigError::Invalid(
                "writer_queue_bytes must be > 0".into(),
            ));
        }
        if self.writer_flush_ms == 0 {
            // A zero interval would make the writer's timer fire in a busy loop.
            return Err(ConfigError::Invalid("writer_flush_ms must be > 0".into()));
        }
        if self.sqlite_cache_mb > MAX_SQLITE_CACHE_MB {
            return Err(ConfigError::Invalid(format!(
                "sqlite_cache_mb must be at most {MAX_SQLITE_CACHE_MB}"
            )));
        }
        if self.writer_cache_mb > MAX_SQLITE_CACHE_MB {
            return Err(ConfigError::Invalid(format!(
                "writer_cache_mb must be at most {MAX_SQLITE_CACHE_MB}"
            )));
        }
        if !(1..=MAX_PINGS_KEPT).contains(&self.pings_kept_per_check) {
            return Err(ConfigError::Invalid(format!(
                "pings_kept_per_check must be between 1 and {MAX_PINGS_KEPT}"
            )));
        }
        if !(1..=MAX_FLIPS_KEPT).contains(&self.flips_kept_per_check) {
            return Err(ConfigError::Invalid(format!(
                "flips_kept_per_check must be between 1 and {MAX_FLIPS_KEPT}"
            )));
        }
        if !(1..=MAX_RETENTION_INTERVAL_SECS).contains(&self.retention_interval_secs) {
            return Err(ConfigError::Invalid(format!(
                "retention_interval_secs must be between 1 and {MAX_RETENTION_INTERVAL_SECS} (7 days)"
            )));
        }
        if self.writer_queue_bytes < self.ping_body_limit {
            // The byte budget is reserved per ping; a budget smaller than one
            // body means even a single full-size ping could never be queued.
            return Err(ConfigError::Invalid(
                "writer_queue_bytes must be at least ping_body_limit".into(),
            ));
        }
        if self.max_connections == 0 {
            return Err(ConfigError::Invalid("max_connections must be > 0".into()));
        }
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            return Err(ConfigError::Invalid(
                "base_url must start with http:// or https://".into(),
            ));
        }
        // Checked here, not only when the listener starts, so that
        // `check-config` rejects it too. `Redirect::new` keeps its own check.
        if self.http_redirect_listen.is_some()
            && !self
                .base_url
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        {
            return Err(ConfigError::Invalid(
                "http_redirect_listen needs an https:// base_url to redirect to".into(),
            ));
        }
        // An empty secret is almost always a missing variable (`${API_KEY}`
        // with API_KEY unset), and an empty api_key would match an empty
        // header. Refuse it loudly instead of silently turning auth off or on.
        for (name, value) in [
            ("api_key", &self.api_key),
            ("metrics_token", &self.metrics_token),
            ("admin_password", &self.admin_password),
            ("secret_key", &self.secret_key),
        ] {
            if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(ConfigError::Invalid(format!(
                    "{name} must not be empty; remove it to leave it unset"
                )));
            }
        }
        Ok(())
    }

    /// Settings that are valid but probably not what the operator meant. Each
    /// entry is one sentence. Logged at `warn` by `app::run` and printed by
    /// `check-config`; this is the only place these are decided, so a warning
    /// is never logged twice.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        let listen_local = listen_is_local(&self.listen);
        if base_url_host(&self.base_url).is_some_and(is_loopback_host) && !listen_local {
            out.push(format!(
                "base_url ({}) points at this machine but listen ({}) is reachable from elsewhere, so the ping URLs and links ferroping shows will not work for other hosts.",
                self.base_url, self.listen
            ));
        }
        if self.admin_password.is_none() && self.api_key.is_none() {
            out.push(
                "Neither admin_password nor api_key is set, so there is no way to create checks."
                    .into(),
            );
        }
        if self.ping_body_limit > MAX_PING_BODY_LIMIT {
            out.push(format!(
                "ping_body_limit ({}) is above 1 MiB; ping bodies are cut to 1 MiB anyway.",
                self.ping_body_limit
            ));
        }
        if !self.is_https() && !listen_local {
            out.push(format!(
                "base_url ({}) is http:// but listen ({}) is reachable beyond this machine, so session cookies will not be marked Secure; put ferroping behind HTTPS and set an https:// base_url.",
                self.base_url, self.listen
            ));
        }
        out
    }

    /// Path of the SQLite database file.
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("ferroping.db")
    }

    /// Whether users reach ferroping over HTTPS (controls the cookie `Secure` flag).
    pub fn is_https(&self) -> bool {
        self.base_url.starts_with("https://")
    }

    /// Which notification targets are allowed (see `notify::target`).
    /// The time zone for alert messages. `validate` has checked it parses.
    pub fn notify_tz(&self) -> chrono_tz::Tz {
        self.notify_timezone.parse().unwrap_or(chrono_tz::UTC)
    }

    pub fn target_policy(&self) -> crate::notify::TargetPolicy {
        crate::notify::TargetPolicy {
            allow_private: self.allow_private_targets,
        }
    }

    /// `base_url` without a trailing slash.
    pub fn base(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }
}

/// Largest `sqlite_cache_mb` and `writer_cache_mb` accepted (4 GiB per connection is already far
/// beyond the 1 CPU / 4 GB target).
const MAX_SQLITE_CACHE_MB: u32 = 4096;
/// Largest `pings_kept_per_check` accepted. The writer trims each check to
/// this many pings on every merge, so 0 would empty every pinged check.
const MAX_PINGS_KEPT: u32 = 10_000;
/// Largest `flips_kept_per_check` accepted, as for pings. 0 is refused too: it
/// would delete every status change, including those whose alerts are pending.
const MAX_FLIPS_KEPT: u32 = 10_000;
/// Longest `retention_interval_secs` accepted: 7 days, the age at which sent
/// alerts are deleted. Far larger values would also overflow the timer.
const MAX_RETENTION_INTERVAL_SECS: u64 = 7 * 24 * 3600;
/// Ping bodies are cut to this many bytes whatever `ping_body_limit` says.
const MAX_PING_BODY_LIMIT: usize = 1024 * 1024;

/// Host part of an `http(s)://` URL, without userinfo, port or IPv6 brackets.
fn base_url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(host_of(authority))
}

/// Strip userinfo, `:port` and `[ ]` from a `host:port` authority.
fn host_of(authority: &str) -> &str {
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(inner) = hostport.strip_prefix('[') {
        return inner.split(']').next().unwrap_or(inner);
    }
    hostport.split(':').next().unwrap_or(hostport)
}

/// `localhost`, `127.0.0.0/8` and `::1`.
fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A unix socket is local (a proxy on this machine fronts it), and so is a
/// loopback TCP address.
fn listen_is_local(listen: &str) -> bool {
    listen.starts_with("unix:") || is_loopback_host(host_of(listen))
}

fn redact(v: &Option<String>) -> &'static str {
    if v.is_some() { "<redacted>" } else { "<unset>" }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Destructure WITHOUT `..`: a new field is a compile error here until
        // someone decides whether it is a secret (redact) or safe to print.
        let Config {
            listen,
            unix_socket_mode,
            data_dir,
            base_url,
            admin_password,
            api_key,
            metrics_token,
            secret_key,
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
            trusted_proxies,
            tls_cert,
            tls_key,
            acme_domains,
            acme_email,
            acme_staging,
            http_redirect_listen,
            max_connections,
            metrics_enabled,
            log_format,
            allow_private_targets,
            notify_timezone,
        } = self;
        f.debug_struct("Config")
            .field("listen", listen)
            .field("unix_socket_mode", unix_socket_mode)
            .field("data_dir", data_dir)
            .field("base_url", base_url)
            .field("admin_password", &redact(admin_password))
            .field("api_key", &redact(api_key))
            .field("metrics_token", &redact(metrics_token))
            .field("secret_key", &redact(secret_key))
            .field("ping_body_limit", ping_body_limit)
            .field("writer_batch_max", writer_batch_max)
            .field("writer_flush_ms", writer_flush_ms)
            .field("writer_queue_capacity", writer_queue_capacity)
            .field("writer_queue_bytes", writer_queue_bytes)
            .field("pings_kept_per_check", pings_kept_per_check)
            .field("flips_kept_per_check", flips_kept_per_check)
            .field("retention_interval_secs", retention_interval_secs)
            .field("sqlite_cache_mb", sqlite_cache_mb)
            .field("writer_cache_mb", writer_cache_mb)
            .field("trusted_proxies", trusted_proxies)
            .field("tls_cert", tls_cert)
            .field("tls_key", tls_key)
            .field("acme_domains", acme_domains)
            .field("acme_email", acme_email)
            .field("acme_staging", acme_staging)
            .field("http_redirect_listen", http_redirect_listen)
            .field("max_connections", max_connections)
            .field("metrics_enabled", metrics_enabled)
            .field("log_format", log_format)
            .field("allow_private_targets", allow_private_targets)
            .field("notify_timezone", notify_timezone)
            .finish()
    }
}

/// Parse permission bits written in octal: `660`, `0660` or `0o660`, at most `777`.
fn parse_octal_mode(s: &str) -> Option<u32> {
    let digits = s.strip_prefix("0o").unwrap_or(s);
    if digits.is_empty() || digits.len() > 4 {
        return None;
    }
    u32::from_str_radix(digits, 8).ok().filter(|m| *m <= 0o777)
}

/// Keep an octal mode as text. An env var such as `FERROPING_UNIX_SOCKET_MODE=0660`
/// reaches serde as the integer 660 (figment parses numbers), and TOML may hold
/// `unix_socket_mode = 660`; both mean the digits `660`, so an integer is turned
/// back into its decimal digits and then read as octal by `parse_octal_mode`.
fn octal_text<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Number(u64),
    }
    Ok(Option::<Raw>::deserialize(d)?.map(|r| match r {
        Raw::Text(s) => s,
        Raw::Number(n) => n.to_string(),
    }))
}

/// Accept either a real list (TOML array) or a comma-separated string (env var).
fn list_or_csv<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: std::str::FromStr + Deserialize<'de>,
    T::Err: fmt::Display,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw<T> {
        List(Vec<T>),
        Csv(String),
    }
    match Raw::<T>::deserialize(d)? {
        Raw::List(v) => Ok(v),
        Raw::Csv(s) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| p.parse::<T>().map_err(serde::de::Error::custom))
            .collect(),
    }
}

#[cfg(test)]
#[allow(clippy::result_large_err)] // figment::Jail's closure signature
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_without_file_or_env() {
        let c = Config::from_figment(Config::figment_defaults()).unwrap();
        assert_eq!(c.listen, "127.0.0.1:7464");
        assert_eq!(c.ping_body_limit, 10_240);
        assert_eq!(c.writer_flush_ms, 150);
        assert_eq!(c.writer_batch_max, 5_000);
        assert_eq!(c.writer_queue_capacity, 100_000);
        assert_eq!(c.writer_queue_bytes, 67_108_864);
        assert_eq!(c.pings_kept_per_check, 100);
        assert!(c.trusted_proxies.is_empty());
        assert!(!c.allow_private_targets);
    }

    #[test]
    fn redirect_listener_needs_an_https_base_url() {
        let with = |base_url: &str| {
            let mut c = Config::from_figment(Config::figment_defaults()).unwrap();
            c.http_redirect_listen = Some("0.0.0.0:80".into());
            c.base_url = base_url.into();
            c.validate()
        };
        let err = with("http://ping.example.com").unwrap_err().to_string();
        assert!(err.contains("http_redirect_listen"), "{err}");
        assert!(with("https://ping.example.com").is_ok());
    }

    #[test]
    fn notify_timezone_is_checked() {
        figment::Jail::expect_with(|jail| {
            assert_eq!(Config::load(None).unwrap().notify_tz(), chrono_tz::UTC);
            jail.set_env("FERROPING_NOTIFY_TIMEZONE", "Asia/Ho_Chi_Minh");
            assert_eq!(
                Config::load(None).unwrap().notify_tz(),
                chrono_tz::Asia::Ho_Chi_Minh
            );
            jail.set_env("FERROPING_NOTIFY_TIMEZONE", "Mars/Olympus");
            assert!(Config::load(None).is_err());
            Ok(())
        });
    }

    #[test]
    fn allow_private_targets_reads_env() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FERROPING_ALLOW_PRIVATE_TARGETS", "true");
            let c = Config::load(None).unwrap();
            assert!(c.allow_private_targets);
            assert!(c.target_policy().allow_private);
            Ok(())
        });
    }

    #[test]
    fn unix_socket_mode_from_env_and_toml() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FERROPING_LISTEN", "unix:/run/f.sock");
            // A leading zero still reads as octal, though figment hands it over as 660.
            jail.set_env("FERROPING_UNIX_SOCKET_MODE", "0660");
            assert_eq!(Config::load(None).unwrap().socket_mode(), Some(0o660));
            jail.set_env("FERROPING_UNIX_SOCKET_MODE", "0o600");
            assert_eq!(Config::load(None).unwrap().socket_mode(), Some(0o600));
            Ok(())
        });
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "f.toml",
                "listen = \"unix:/run/f.sock\"\nunix_socket_mode = 666\n",
            )?;
            let c = Config::load(Some(Path::new("f.toml"))).unwrap();
            assert_eq!(c.socket_mode(), Some(0o666));
            Ok(())
        });
    }

    #[test]
    fn unix_socket_mode_is_checked() {
        let unix = |mode: &str| {
            let mut c = Config {
                listen: "unix:/run/f.sock".into(),
                ..Config::default()
            };
            c.unix_socket_mode = Some(mode.into());
            c.validate()
        };
        assert!(unix("660").is_ok());
        assert!(unix("0777").is_ok());
        for bad in ["", "8", "1777", "0o", "rw-rw----", "-1"] {
            assert!(unix(bad).is_err(), "{bad:?} must be refused");
        }
        let tcp = Config {
            unix_socket_mode: Some("660".into()),
            ..Config::default()
        };
        let err = tcp.validate().unwrap_err().to_string();
        assert!(err.contains("unix:"), "{err}");
        assert_eq!(Config::default().socket_mode(), None);
    }

    #[test]
    fn env_overrides_and_lists_are_comma_separated() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FERROPING_LISTEN", "unix:/run/f.sock");
            jail.set_env("FERROPING_TRUSTED_PROXIES", "127.0.0.1/32, 10.0.0.0/8");
            jail.set_env("FERROPING_ACME_DOMAINS", "a.example.com,b.example.com");
            let c = Config::load(None).unwrap();
            assert_eq!(c.listen, "unix:/run/f.sock");
            assert_eq!(c.trusted_proxies.len(), 2);
            assert_eq!(c.acme_domains, vec!["a.example.com", "b.example.com"]);
            Ok(())
        });
    }

    #[test]
    fn toml_file_is_read_and_env_wins() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "f.toml",
                "listen = \"0.0.0.0:9000\"\nping_body_limit = 42\n",
            )?;
            jail.set_env("FERROPING_PING_BODY_LIMIT", "7");
            let c = Config::load(Some(std::path::Path::new("f.toml"))).unwrap();
            assert_eq!(c.listen, "0.0.0.0:9000");
            assert_eq!(c.ping_body_limit, 7);
            Ok(())
        });
    }

    #[test]
    fn zero_queue_bytes_is_rejected_and_env_sets_it() {
        figment::Jail::expect_with(|jail| {
            jail.set_env("FERROPING_WRITER_QUEUE_BYTES", "0");
            assert!(Config::load(None).is_err());
            jail.set_env("FERROPING_WRITER_QUEUE_BYTES", "20480");
            assert_eq!(Config::load(None).unwrap().writer_queue_bytes, 20480);
            Ok(())
        });
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let mut c = Config::from_figment(Config::figment_defaults()).unwrap();
        c.admin_password = Some("hunter2".into());
        c.api_key = Some("k3y".into());
        c.metrics_token = Some("m3tr1c".into());
        let s = format!("{c:?}");
        assert!(!s.contains("hunter2"));
        assert!(!s.contains("k3y"));
        assert!(!s.contains("m3tr1c"));
    }

    /// `FERROPING_API_KEY: ${API_KEY}` in a compose file with the variable
    /// unset yields an empty string, not "unset". An empty key would match an
    /// empty header and open the whole API, so startup must refuse it.
    #[test]
    fn empty_secrets_are_rejected() {
        for var in ["API_KEY", "ADMIN_PASSWORD", "SECRET_KEY", "METRICS_TOKEN"] {
            figment::Jail::expect_with(|jail| {
                jail.set_env(format!("FERROPING_{var}"), "  ");
                let err = Config::load(None).expect_err(var);
                assert!(
                    err.to_string().contains("must not be empty"),
                    "{var}: {err}"
                );
                Ok(())
            });
        }
    }

    #[test]
    fn https_detection_uses_base_url() {
        let mut c = Config::from_figment(Config::figment_defaults()).unwrap();
        assert!(!c.is_https());
        c.base_url = "https://ping.example.com".into();
        assert!(c.is_https());
    }

    fn cfg(f: impl FnOnce(&mut Config)) -> Config {
        let mut c = Config {
            admin_password: Some("pw".into()),
            ..Config::default()
        };
        f(&mut c);
        c
    }

    fn has(c: &Config, needle: &str) -> bool {
        c.warnings().iter().any(|w| w.contains(needle))
    }

    #[test]
    fn default_config_with_a_password_has_no_warnings() {
        assert!(cfg(|_| {}).warnings().is_empty());
    }

    #[test]
    fn warns_when_base_url_is_loopback_but_listen_is_public() {
        let c = cfg(|c| c.listen = "0.0.0.0:7464".into());
        assert!(has(&c, "points at this machine"));
        // Loopback listener, unix socket, and a real hostname are all fine.
        assert!(!has(&cfg(|_| {}), "points at this machine"));
        let c = cfg(|c| c.listen = "unix:/run/f.sock".into());
        assert!(!has(&c, "points at this machine"));
        let c = cfg(|c| {
            c.listen = "0.0.0.0:7464".into();
            c.base_url = "https://ping.example.com".into();
        });
        assert!(!has(&c, "points at this machine"));
    }

    #[test]
    fn loopback_detection_covers_localhost_127_and_ipv6() {
        for base in [
            "http://localhost:7464",
            "http://LOCALHOST",
            "http://127.0.0.1",
            "http://127.1.2.3:80/x",
            "http://[::1]:7464",
        ] {
            let c = cfg(|c| {
                c.base_url = base.into();
                c.listen = "0.0.0.0:7464".into();
            });
            assert!(has(&c, "points at this machine"), "{base}");
        }
        for listen in ["localhost:7464", "127.9.9.9:1", "[::1]:7464"] {
            let c = cfg(|c| c.listen = listen.into());
            assert!(c.warnings().is_empty(), "{listen}: {:?}", c.warnings());
        }
    }

    #[test]
    fn warns_when_nothing_can_create_checks() {
        let c = Config::default();
        assert!(has(&c, "no way to create checks"));
        assert!(!has(&cfg(|_| {}), "no way to create checks"));
        let c = cfg(|c| {
            c.admin_password = None;
            c.api_key = Some("k".into());
        });
        assert!(!has(&c, "no way to create checks"));
    }

    #[test]
    fn warns_when_ping_body_limit_exceeds_1_mib() {
        let c = cfg(|c| {
            c.ping_body_limit = 1024 * 1024 + 1;
            c.writer_queue_bytes = 8 * 1024 * 1024;
        });
        assert!(has(&c, "ping_body_limit"));
        let c = cfg(|c| c.ping_body_limit = 1024 * 1024);
        assert!(!has(&c, "ping_body_limit"));
    }

    #[test]
    fn warns_about_insecure_cookies_only_for_plain_http_on_a_public_listener() {
        let w = |base: &str, listen: &str| {
            has(
                &cfg(|c| {
                    c.base_url = base.into();
                    c.listen = listen.into();
                }),
                "not be marked Secure",
            )
        };
        assert!(w("http://example.com", "0.0.0.0:7464"));
        assert!(!w("https://example.com", "0.0.0.0:7464"));
        assert!(!w("http://127.0.0.1:7464", "127.0.0.1:7464"));
        assert!(!w("http://example.com", "unix:/run/ferroping.sock"));
    }

    #[test]
    fn flush_ms_zero_is_rejected() {
        let c = cfg(|c| c.writer_flush_ms = 0);
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("writer_flush_ms")
        );
    }

    #[test]
    fn oversized_sqlite_cache_is_rejected() {
        assert!(cfg(|c| c.sqlite_cache_mb = 4096).validate().is_ok());
        let c = cfg(|c| c.sqlite_cache_mb = 4097);
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("sqlite_cache_mb")
        );
        assert!(cfg(|c| c.writer_cache_mb = 4096).validate().is_ok());
        let c = cfg(|c| c.writer_cache_mb = 4097);
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("writer_cache_mb")
        );
    }

    #[test]
    fn pings_kept_range_is_checked() {
        assert!(cfg(|c| c.pings_kept_per_check = 0).validate().is_err());
        assert!(cfg(|c| c.pings_kept_per_check = 10_001).validate().is_err());
        assert!(cfg(|c| c.pings_kept_per_check = 1).validate().is_ok());
        assert!(cfg(|c| c.pings_kept_per_check = 10_000).validate().is_ok());
    }

    #[test]
    fn flips_kept_range_is_checked() {
        assert!(cfg(|c| c.flips_kept_per_check = 0).validate().is_err());
        assert!(cfg(|c| c.flips_kept_per_check = 10_001).validate().is_err());
        assert!(cfg(|c| c.flips_kept_per_check = 1).validate().is_ok());
        assert!(cfg(|c| c.flips_kept_per_check = 10_000).validate().is_ok());
    }

    #[test]
    fn retention_interval_range_is_checked() {
        let err = cfg(|c| c.retention_interval_secs = 0)
            .validate()
            .unwrap_err();
        assert!(err.to_string().contains("retention_interval_secs"));
        assert!(
            cfg(|c| c.retention_interval_secs = 604_801)
                .validate()
                .is_err()
        );
        assert!(cfg(|c| c.retention_interval_secs = 1).validate().is_ok());
        assert!(
            cfg(|c| c.retention_interval_secs = 604_800)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn queue_bytes_smaller_than_one_ping_body_is_rejected() {
        let c = cfg(|c| {
            c.ping_body_limit = 10_240;
            c.writer_queue_bytes = 10_239;
        });
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("writer_queue_bytes")
        );
        assert!(cfg(|c| c.writer_queue_bytes = 10_240).validate().is_ok());
    }

    #[test]
    fn debug_output_never_contains_any_secret() {
        let c = cfg(|c| {
            c.admin_password = Some("s3cret-pw".into());
            c.api_key = Some("s3cret-api".into());
            c.metrics_token = Some("s3cret-met".into());
            c.secret_key = Some("s3cret-key".into());
        });
        for form in [format!("{c:?}"), format!("{c:#?}")] {
            assert!(!form.contains("s3cret"), "{form}");
        }
    }
}
