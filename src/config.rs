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
    /// SQLite page cache per connection, in MiB. Bigger = faster writes with many checks.
    pub sqlite_cache_mb: u32,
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
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:8000".into(),
            data_dir: PathBuf::from("./data"),
            base_url: "http://127.0.0.1:8000".into(),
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

    fn validate(&self) -> Result<(), ConfigError> {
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
        if self.max_connections == 0 {
            return Err(ConfigError::Invalid("max_connections must be > 0".into()));
        }
        if !(self.base_url.starts_with("http://") || self.base_url.starts_with("https://")) {
            return Err(ConfigError::Invalid(
                "base_url must start with http:// or https://".into(),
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

    /// Path of the SQLite database file.
    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("ferroping.db")
    }

    /// Whether users reach ferroping over HTTPS (controls the cookie `Secure` flag).
    pub fn is_https(&self) -> bool {
        self.base_url.starts_with("https://")
    }

    /// Which notification targets are allowed (see `notify::target`).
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

fn redact(v: &Option<String>) -> &'static str {
    if v.is_some() { "<redacted>" } else { "<unset>" }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("data_dir", &self.data_dir)
            .field("base_url", &self.base_url)
            .field("admin_password", &redact(&self.admin_password))
            .field("api_key", &redact(&self.api_key))
            .field("metrics_token", &redact(&self.metrics_token))
            .field("secret_key", &redact(&self.secret_key))
            .field("ping_body_limit", &self.ping_body_limit)
            .field("writer_batch_max", &self.writer_batch_max)
            .field("writer_flush_ms", &self.writer_flush_ms)
            .field("writer_queue_capacity", &self.writer_queue_capacity)
            .field("writer_queue_bytes", &self.writer_queue_bytes)
            .field("pings_kept_per_check", &self.pings_kept_per_check)
            .field("flips_kept_per_check", &self.flips_kept_per_check)
            .field("retention_interval_secs", &self.retention_interval_secs)
            .field("sqlite_cache_mb", &self.sqlite_cache_mb)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("acme_domains", &self.acme_domains)
            .field("acme_email", &self.acme_email)
            .field("acme_staging", &self.acme_staging)
            .field("http_redirect_listen", &self.http_redirect_listen)
            .field("max_connections", &self.max_connections)
            .field("metrics_enabled", &self.metrics_enabled)
            .field("log_format", &self.log_format)
            .field("allow_private_targets", &self.allow_private_targets)
            .finish()
    }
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
        assert_eq!(c.listen, "127.0.0.1:8000");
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
            jail.set_env("FERROPING_WRITER_QUEUE_BYTES", "1024");
            assert_eq!(Config::load(None).unwrap().writer_queue_bytes, 1024);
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
}
