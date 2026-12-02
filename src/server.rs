//! Listeners: how ferroping accepts connections.
//!
//! Four modes, picked from config by [`ListenMode::from_config`]:
//!
//! | Mode       | When                                   | Typical use                    |
//! |------------|----------------------------------------|--------------------------------|
//! | `Tcp`      | `listen = "host:port"`                 | behind Caddy / nginx / Traefik |
//! | `Unix`     | `listen = "unix:/path.sock"`           | proxy on the same machine      |
//! | `TlsFiles` | `tls_cert` + `tls_key` set             | you already have certificates  |
//! | `Acme`     | `acme_domains` set (feature `tls`)     | standalone, Let's Encrypt      |
//!
//! Rust concepts shown here:
//! - `#[cfg(feature = "tls")]`: code that only exists when a Cargo feature is on,
//!   so a proxy-only build carries no TLS code at all.
//! - A hand-written accept loop: `tokio-rustls` does the TLS handshake and
//!   `hyper-util` speaks HTTP/1 + HTTP/2 over the encrypted stream.
//! - `tokio::sync::watch` as a broadcast "please stop" signal shared by tasks.

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::Request;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};

use crate::config::Config;

/// Where and how to accept connections.
#[derive(Debug, Clone)]
pub enum ListenMode {
    Tcp(SocketAddr),
    Unix(PathBuf),
    TlsFiles {
        addr: SocketAddr,
        cert: PathBuf,
        key: PathBuf,
    },
    Acme {
        addr: SocketAddr,
        domains: Vec<String>,
        email: Option<String>,
        staging: bool,
        cache_dir: PathBuf,
    },
}

impl ListenMode {
    /// Work out the listen mode from config, rejecting contradictory settings.
    pub fn from_config(cfg: &Config) -> anyhow::Result<ListenMode> {
        if let Some(path) = cfg.listen.strip_prefix("unix:") {
            if cfg.tls_cert.is_some() || !cfg.acme_domains.is_empty() {
                bail!("TLS settings cannot be combined with a unix socket listener");
            }
            return Ok(ListenMode::Unix(PathBuf::from(path)));
        }
        let addr: SocketAddr = cfg
            .listen
            .parse()
            .with_context(|| format!("invalid listen address {:?}", cfg.listen))?;
        let has_files = cfg.tls_cert.is_some() || cfg.tls_key.is_some();
        let has_acme = !cfg.acme_domains.is_empty();
        match (has_files, has_acme) {
            (false, false) => Ok(ListenMode::Tcp(addr)),
            (true, true) => bail!("set either tls_cert/tls_key or acme_domains, not both"),
            (true, false) => match (&cfg.tls_cert, &cfg.tls_key) {
                (Some(cert), Some(key)) => Ok(ListenMode::TlsFiles {
                    addr,
                    cert: cert.clone(),
                    key: key.clone(),
                }),
                _ => bail!("tls_cert and tls_key must be set together"),
            },
            (false, true) => Ok(ListenMode::Acme {
                addr,
                domains: cfg.acme_domains.clone(),
                email: cfg.acme_email.clone(),
                staging: cfg.acme_staging,
                cache_dir: cfg.data_dir.join("acme"),
            }),
        }
    }
}

/// Serve `router` until `shutdown` completes, then finish in-flight requests.
///
/// `redirect`, when set, also runs a plain-HTTP listener that answers every
/// request with a 308 redirect to the same path on `https://`.
pub async fn serve(
    router: Router,
    mode: ListenMode,
    redirect: Option<SocketAddr>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    // Fan the single shutdown future out to every listener.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_tx.send(true);
    });

    let redirect_task = redirect.map(|addr| tokio::spawn(serve_redirect(addr, stop_rx.clone())));

    let result = match mode {
        ListenMode::Tcp(addr) => serve_tcp(router, addr, stop_rx).await,
        ListenMode::Unix(path) => serve_unix(router, path, stop_rx).await,
        #[cfg(feature = "tls")]
        ListenMode::TlsFiles { addr, cert, key } => {
            let config = tls::config_from_files(&cert, &key)?;
            tls::serve(router, addr, tls::Source::Static(config), stop_rx).await
        }
        #[cfg(feature = "tls")]
        ListenMode::Acme {
            addr,
            domains,
            email,
            staging,
            cache_dir,
        } => {
            let source = tls::acme_source(domains, email, staging, cache_dir);
            tls::serve(router, addr, source, stop_rx).await
        }
        #[cfg(not(feature = "tls"))]
        ListenMode::TlsFiles { .. } | ListenMode::Acme { .. } => {
            bail!(
                "this build has no TLS support; rebuild with `--features tls` or use a reverse proxy"
            )
        }
    };

    if let Some(t) = redirect_task {
        t.abort();
    }
    result
}

/// Resolves once the stop flag flips to `true` (or its sender is gone).
async fn stopped(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

async fn serve_tcp(
    router: Router,
    addr: SocketAddr,
    stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(%addr, "listening (http)");
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stopped(stop))
    .await?;
    Ok(())
}

#[cfg(unix)]
async fn serve_unix(
    router: Router,
    path: PathBuf,
    stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    // A socket file left by a previous run blocks `bind`; remove it, but never
    // delete anything that is not a socket.
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() {
            bail!(
                "{} exists and is not a socket; refusing to replace it",
                path.display()
            );
        }
        std::fs::remove_file(&path)
            .with_context(|| format!("removing stale {}", path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(&path)
        .with_context(|| format!("binding {}", path.display()))?;
    tracing::info!(path = %path.display(), "listening (unix socket)");
    // No peer address over a unix socket: the proxy's X-Forwarded-For is the
    // only source, so `trusted_proxies` should include the proxy.
    axum::serve(listener, router.into_make_service())
        .with_graceful_shutdown(stopped(stop))
        .await?;
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[cfg(not(unix))]
async fn serve_unix(
    _router: Router,
    _path: PathBuf,
    _stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    bail!("unix sockets are not supported on this platform")
}

/// Plain-HTTP listener that sends everyone to HTTPS.
async fn serve_redirect(
    addr: SocketAddr,
    stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding redirect listener {addr}"))?;
    tracing::info!(%addr, "listening (http → https redirect)");
    let app = Router::new().fallback(redirect_to_https);
    axum::serve(listener, app)
        .with_graceful_shutdown(stopped(stop))
        .await?;
    Ok(())
}

async fn redirect_to_https(req: Request) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(strip_port);
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "missing Host header").into_response();
    };
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    match format!("https://{host}{path}").parse::<Uri>() {
        Ok(uri) => (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, uri.to_string())],
        )
            .into_response(),
        Err(_) => (StatusCode::BAD_REQUEST, "bad Host header").into_response(),
    }
}

/// `example.com:80` → `example.com`; `[::1]:80` → `[::1]`.
fn strip_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) && !h.ends_with(':') => h,
        _ => host,
    }
}

#[cfg(feature = "tls")]
mod tls {
    //! HTTPS: TLS handshake with rustls, then HTTP/1 or HTTP/2 via hyper.

    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Context;
    use axum::Router;
    use axum::extract::ConnectInfo;
    use futures_util::StreamExt;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::server::graceful::GracefulShutdown;
    use rustls::ServerConfig;
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::io::AsyncWriteExt;
    use tokio_rustls::LazyConfigAcceptor;
    use tower_service::Service;

    /// How long to wait for in-flight requests on shutdown.
    const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
    /// A client that has not finished the TLS handshake by now is dropped.
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

    pub enum Source {
        /// Certificate files loaded at start-up.
        Static(Arc<ServerConfig>),
        /// Certificates obtained and renewed automatically (TLS-ALPN-01).
        Acme {
            default: Arc<ServerConfig>,
            challenge: Arc<ServerConfig>,
        },
    }

    fn with_alpn(mut config: ServerConfig) -> Arc<ServerConfig> {
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Arc::new(config)
    }

    pub fn config_from_files(cert: &Path, key: &Path) -> anyhow::Result<Arc<ServerConfig>> {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
            .with_context(|| format!("reading {}", cert.display()))?
            .collect::<Result<_, _>>()
            .with_context(|| format!("parsing {}", cert.display()))?;
        anyhow::ensure!(
            !certs.is_empty(),
            "{} holds no certificates",
            cert.display()
        );
        let key = PrivateKeyDer::from_pem_file(key)
            .with_context(|| format!("reading private key {}", key.display()))?;
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("certificate and key do not match")?;
        Ok(with_alpn(config))
    }

    /// Start the ACME state machine in the background and return TLS configs
    /// that use whatever certificate it currently holds.
    pub fn acme_source(
        domains: Vec<String>,
        email: Option<String>,
        staging: bool,
        cache_dir: PathBuf,
    ) -> Source {
        let mut state = rustls_acme::AcmeConfig::new(domains)
            .contact(email.into_iter().map(|e| format!("mailto:{e}")))
            .cache(rustls_acme::caches::DirCache::new(cache_dir))
            .directory_lets_encrypt(!staging)
            .state();
        let default = with_alpn(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_cert_resolver(state.resolver()),
        );
        let challenge = state.challenge_rustls_config();
        tokio::spawn(async move {
            // Driving the stream performs orders and renewals.
            while let Some(event) = state.next().await {
                match event {
                    Ok(ok) => tracing::info!(?ok, "acme"),
                    Err(err) => tracing::error!(error = %err, "acme"),
                }
            }
        });
        Source::Acme { default, challenge }
    }

    pub async fn serve(
        router: Router,
        addr: SocketAddr,
        source: Source,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        tracing::info!(%addr, "listening (https)");
        let source = Arc::new(source);
        let graceful = GracefulShutdown::new();
        let stop_signal = super::stopped(stop);
        tokio::pin!(stop_signal);

        loop {
            let (tcp, peer) = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(conn) => conn,
                    Err(e) => {
                        // Usually "too many open files": back off briefly.
                        tracing::warn!(error = %e, "accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                },
                _ = &mut stop_signal => break,
            };
            let _ = tcp.set_nodelay(true);
            let source = source.clone();
            let router = router.clone();
            let watcher = graceful.watcher();
            tokio::spawn(async move {
                let handshake = async {
                    let start =
                        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp).await?;
                    let config = match &*source {
                        Source::Static(c) => c.clone(),
                        Source::Acme { default, challenge } => {
                            if rustls_acme::is_tls_alpn_challenge(&start.client_hello()) {
                                // The CA validating our domain: answer and hang up.
                                let mut tls = start.into_stream(challenge.clone()).await?;
                                tls.shutdown().await?;
                                return Ok(None);
                            }
                            default.clone()
                        }
                    };
                    start.into_stream(config).await.map(Some)
                };
                let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
                    Ok(Ok(Some(tls))) => tls,
                    Ok(Ok(None)) => return,
                    Ok(Err(e)) => {
                        tracing::debug!(%peer, error = %e, "tls handshake failed");
                        return;
                    }
                    Err(_) => return,
                };
                // Give handlers the real peer address, as the TCP mode does.
                let svc = hyper::service::service_fn(
                    move |mut req: hyper::Request<hyper::body::Incoming>| {
                        req.extensions_mut().insert(ConnectInfo(peer));
                        router.clone().call(req)
                    },
                );
                let builder = Builder::new(TokioExecutor::new());
                let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls), svc);
                if let Err(e) = watcher.watch(conn.into_owned()).await {
                    tracing::debug!(%peer, error = %e, "connection error");
                }
            });
        }

        tracing::info!("draining https connections");
        if tokio::time::timeout(DRAIN_TIMEOUT, graceful.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("some connections did not finish in time");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::strip_port;

    #[test]
    fn strip_port_variants() {
        assert_eq!(strip_port("example.com"), "example.com");
        assert_eq!(strip_port("example.com:80"), "example.com");
        assert_eq!(strip_port("[::1]:80"), "[::1]");
        assert_eq!(strip_port("[::1]"), "[::1]");
    }
}
