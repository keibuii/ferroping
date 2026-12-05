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
//! - One hand-written accept loop for every mode (`serve_listener`): a trait
//!   (`Listener`) hides whether connections come from TCP or a unix socket, and
//!   a closure turns each one into the stream HTTP runs over (as is, or after a
//!   `tokio-rustls` handshake). `hyper-util` then speaks HTTP/1 + HTTP/2.
//! - A `Semaphore` caps open connections; a permit lives as long as its
//!   connection task.
//! - `tokio::sync::watch` as a broadcast "please stop" signal shared by tasks.
//!
//! The optional HTTP → HTTPS redirect listener (`Redirect`) runs on the same
//! accept loop, with its own connection permits.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};

use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Semaphore;
use tower_service::Service;

use crate::common::config::Config;

/// Where and how to accept connections.
#[derive(Debug, Clone)]
pub enum ListenMode {
    Tcp(SocketAddr),
    /// `mode`: permission bits set on the socket file right after it is
    /// created (`unix_socket_mode`); `None` leaves what the umask gave.
    Unix {
        path: PathBuf,
        mode: Option<u32>,
    },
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
            return Ok(ListenMode::Unix {
                path: PathBuf::from(path),
                mode: cfg.socket_mode(),
            });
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

/// The plain-HTTP listener that sends every request to HTTPS
/// (`http_redirect_listen`).
#[derive(Debug, Clone)]
pub struct Redirect {
    pub addr: SocketAddr,
    /// `https://host[:port]` from `base_url`, without a trailing slash.
    pub to: String,
}

impl Redirect {
    /// Clients are sent to `base_url`'s host and port. The request's `Host`
    /// header is never used: a client could set it to anything, and the
    /// redirect would then point wherever it chose.
    pub fn new(addr: SocketAddr, base_url: &str) -> anyhow::Result<Redirect> {
        let rest = base_url
            .get(..8)
            .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
            .map(|_| &base_url[8..])
            .with_context(|| {
                format!("http_redirect_listen needs an https:// base_url to redirect to, not {base_url:?}")
            })?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        // Drop any `user:pass@`: it does not belong in a redirect.
        let host_port = authority.rsplit('@').next().unwrap_or("");
        if host_port.is_empty() {
            bail!("base_url {base_url:?} has no host to redirect to");
        }
        Ok(Redirect {
            addr,
            to: format!("https://{host_port}"),
        })
    }
}

/// Serve `router` until `shutdown` completes, then finish in-flight requests.
///
/// `redirect`, when set, also runs a plain-HTTP listener that answers every
/// request with a 308 redirect to the same path on `https://`. It is bound
/// before anything else, so a port conflict is a startup error.
///
/// At most `max_connections` connections are open at once; past that, new
/// clients wait in the kernel's accept queue.
///
/// `on_listening` runs once, right after the main listener is bound, i.e.
/// from the moment clients can reach us.
pub async fn serve(
    router: Router,
    mode: ListenMode,
    redirect: Option<Redirect>,
    max_connections: usize,
    shutdown: impl Future<Output = ()> + Send + 'static,
    on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    // Bind here, not inside the spawned task: there a bind error would only
    // end that task, and nobody would notice that port 80 never answers.
    let redirect_listener = match redirect {
        Some(r) => {
            let listener = tokio::net::TcpListener::bind(r.addr)
                .await
                .with_context(|| format!("binding redirect listener {}", r.addr))?;
            tracing::info!(addr = %r.addr, to = %r.to, "listening (http → https redirect)");
            Some((listener, r.to))
        }
        None => None,
    };

    // Fan the single shutdown future out to every listener.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop_tx.send(true);
    });

    // The redirect listener uses the same accept loop as the main one, so it
    // gets the same header timeout and connection cap (with its own permits).
    let redirect_task = redirect_listener.map(|(listener, to)| {
        let app = Router::new()
            .fallback(redirect_to_https)
            .with_state(Arc::<str>::from(to));
        tokio::spawn(serve_listener(
            listener,
            app,
            stop_rx.clone(),
            max_connections,
            |io, _| async { Some((io, false)) },
        ))
    });

    let result = match mode {
        ListenMode::Tcp(addr) => {
            serve_tcp(router, addr, stop_rx, max_connections, on_listening).await
        }
        ListenMode::Unix { path, mode } => {
            serve_unix(router, path, mode, stop_rx, max_connections, on_listening).await
        }
        #[cfg(feature = "tls")]
        ListenMode::TlsFiles { addr, cert, key } => {
            let config = tls::config_from_files(&cert, &key)?;
            let source = tls::Source::Static(config);
            tls::serve(router, addr, source, stop_rx, max_connections, on_listening).await
        }
        #[cfg(feature = "tls")]
        ListenMode::Acme {
            addr,
            domains,
            email,
            staging,
            cache_dir,
        } => {
            // Account and certificate keys live here: private to this user.
            crate::db::ensure_private_dir(&cache_dir)
                .with_context(|| format!("cannot prepare ACME cache {}", cache_dir.display()))?;
            let source = tls::acme_source(domains, email, staging, cache_dir);
            tls::serve(router, addr, source, stop_rx, max_connections, on_listening).await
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

/// A client must finish sending a request's headers within this time, or the
/// connection is closed. Without it, a client that opens connections and then
/// sends nothing ("slowloris") holds each one, and its file descriptor, forever.
/// (Shorter in unit tests, which wait for it in real time.)
pub(crate) const HEADER_READ_TIMEOUT: Duration =
    Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How long to wait for in-flight requests on shutdown. Bounded so a stuck
/// client cannot delay the writer's final flush until the process is killed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

/// A source of connections: a TCP listener or a unix socket listener.
trait Listener: Send + 'static {
    type Io: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    /// The next connection and, for TCP, the peer address.
    fn accept(&self) -> impl Future<Output = io::Result<(Self::Io, Option<SocketAddr>)>> + Send;
}

impl Listener for tokio::net::TcpListener {
    type Io = tokio::net::TcpStream;
    async fn accept(&self) -> io::Result<(Self::Io, Option<SocketAddr>)> {
        let (tcp, peer) = tokio::net::TcpListener::accept(self).await?;
        let _ = tcp.set_nodelay(true);
        Ok((tcp, Some(peer)))
    }
}

#[cfg(unix)]
impl Listener for tokio::net::UnixListener {
    type Io = tokio::net::UnixStream;
    async fn accept(&self) -> io::Result<(Self::Io, Option<SocketAddr>)> {
        let (stream, _) = tokio::net::UnixListener::accept(self).await?;
        Ok((stream, None))
    }
}

/// HTTP settings shared by every listener, for one protocol.
///
/// The protocol is fixed per connection (HTTP/1 for plain sockets, the ALPN
/// choice for TLS) instead of sniffed from the first bytes: while sniffing,
/// hyper has no timeout, so a client that sends nothing would never be dropped.
fn http_builder(h2: bool) -> Builder<TokioExecutor> {
    let builder = Builder::new(TokioExecutor::new());
    if h2 {
        let mut builder = builder.http2_only();
        // Drop HTTP/2 connections whose peer stops answering pings.
        builder
            .http2()
            .timer(TokioTimer::new())
            .keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10));
        builder
    } else {
        let mut builder = builder.http1_only();
        // hyper ignores `header_read_timeout` unless a timer is set. It also
        // covers the wait for the next request on a kept-alive connection.
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_READ_TIMEOUT);
        builder
    }
}

/// The accept loop used by every listen mode.
///
/// `wrap` turns a raw connection into the stream HTTP is spoken over (the
/// connection itself, or the result of a TLS handshake) and says whether that
/// stream speaks HTTP/2. It runs inside the connection's own task, so a slow
/// handshake never blocks `accept`. `None` drops the connection.
async fn serve_listener<L, W, F, S>(
    listener: L,
    router: Router,
    stop: tokio::sync::watch::Receiver<bool>,
    max_connections: usize,
    wrap: W,
) -> anyhow::Result<()>
where
    L: Listener,
    W: Fn(L::Io, Option<SocketAddr>) -> F,
    F: Future<Output = Option<(S, bool)>> + Send + 'static,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let limit = Arc::new(Semaphore::new(max_connections.max(1)));
    let h1 = Arc::new(http_builder(false));
    let h2 = Arc::new(http_builder(true));
    let graceful = GracefulShutdown::new();
    let stop_signal = stopped(stop);
    tokio::pin!(stop_signal);

    loop {
        // Wait for a free slot first: past the limit, clients queue in the
        // kernel instead of each costing a task and a buffer here.
        let permit = tokio::select! {
            p = limit.clone().acquire_owned() => p.expect("the semaphore is never closed"),
            _ = &mut stop_signal => break,
        };
        let (io, peer) = tokio::select! {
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
        let stream = wrap(io, peer);
        let router = router.clone();
        let (h1, h2) = (h1.clone(), h2.clone());
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            let _permit = permit; // released when the connection ends
            let Some((stream, is_h2)) = stream.await else {
                return;
            };
            // Give handlers the peer address (unix sockets have none).
            let svc = hyper::service::service_fn(
                move |mut req: hyper::Request<hyper::body::Incoming>| {
                    if let Some(peer) = peer {
                        req.extensions_mut().insert(ConnectInfo(peer));
                    }
                    router.clone().call(req)
                },
            );
            let builder = if is_h2 { h2 } else { h1 };
            // `serve_connection`, not `_with_upgrades`: the latter ignores the
            // protocol chosen above and sniffs again. Nothing here upgrades.
            let conn = builder.serve_connection(TokioIo::new(stream), svc);
            if let Err(e) = watcher.watch(conn).await {
                tracing::debug!(error = %e, "connection error");
            }
        });
    }

    tracing::info!("draining connections");
    if tokio::time::timeout(DRAIN_TIMEOUT, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("some connections did not finish in time");
    }
    Ok(())
}

async fn serve_tcp(
    router: Router,
    addr: SocketAddr,
    stop: tokio::sync::watch::Receiver<bool>,
    max_connections: usize,
    on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(%addr, "listening (http)");
    on_listening();
    serve_listener(listener, router, stop, max_connections, |io, _| async {
        Some((io, false))
    })
    .await
}

#[cfg(unix)]
async fn serve_unix(
    router: Router,
    path: PathBuf,
    mode: Option<u32>,
    stop: tokio::sync::watch::Receiver<bool>,
    max_connections: usize,
    on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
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
    // Connecting to a unix socket needs write permission on its file. A proxy
    // running as another user (nginx as www-data, say) can only connect if the
    // operator opens the mode up, e.g. 660 plus a shared group. Set before
    // `on_listening`, so nothing is told the socket is ready before it is.
    if let Some(mode) = mode {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting mode {mode:o} on {}", path.display()))?;
    }
    tracing::info!(path = %path.display(), "listening (unix socket)");
    on_listening();
    // No peer address over a unix socket: the proxy on the other end is
    // trusted as is (`client_ip`), so its X-Forwarded-For is the only source.
    // `trusted_proxies` matters only for further proxies in front of it.
    let served = serve_listener(listener, router, stop, max_connections, |io, _| async {
        Some((io, false))
    })
    .await;
    let _ = std::fs::remove_file(&path);
    served
}

#[cfg(not(unix))]
async fn serve_unix(
    _router: Router,
    _path: PathBuf,
    _mode: Option<u32>,
    _stop: tokio::sync::watch::Receiver<bool>,
    _max_connections: usize,
    _on_listening: impl FnOnce(),
) -> anyhow::Result<()> {
    bail!("unix sockets are not supported on this platform")
}

/// Answer with a 308 to the same path and query on the HTTPS origin `to`.
async fn redirect_to_https(State(to): State<Arc<str>>, uri: Uri) -> Response {
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    match HeaderValue::try_from(format!("{to}{path}")) {
        Ok(location) => (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, location)],
        )
            .into_response(),
        Err(_) => (StatusCode::BAD_REQUEST, "bad request target").into_response(),
    }
}

#[cfg(feature = "tls")]
mod tls {
    //! HTTPS: TLS handshake with rustls; the shared accept loop does the rest.

    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::Context;
    use axum::Router;
    use futures_util::StreamExt;
    use rustls::ServerConfig;
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    use tokio::io::AsyncWriteExt;
    use tokio_rustls::LazyConfigAcceptor;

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
        max_connections: usize,
        on_listening: impl FnOnce(),
    ) -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        tracing::info!(%addr, "listening (https)");
        on_listening();
        let source = Arc::new(source);
        super::serve_listener(listener, router, stop, max_connections, move |tcp, peer| {
            let source = source.clone();
            async move {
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
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
                    Ok(Ok(tls)) => tls.map(|tls| {
                        let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
                        (tls, h2)
                    }),
                    Ok(Err(e)) => {
                        let e: std::io::Error = e;
                        tracing::debug!(?peer, error = %e, "tls handshake failed");
                        None
                    }
                    Err(_) => None,
                }
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Serve `router` on a free port with at most `max` connections.
    /// Returns the address and the sender that stops the server.
    async fn start(
        router: Router,
        max: usize,
    ) -> (
        SocketAddr,
        tokio::sync::watch::Sender<bool>,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(serve_listener(listener, router, rx, max, |io, _| async {
            Some((io, false))
        }));
        (addr, tx, task)
    }

    fn hello() -> Router {
        Router::new().route("/", axum::routing::get(|| async { "hi" }))
    }

    async fn get(addr: SocketAddr) -> TcpStream {
        let mut c = TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        c
    }

    /// A client that connects and never sends a request is disconnected.
    #[tokio::test]
    async fn idle_connection_is_closed_after_the_header_timeout() {
        let (addr, _stop, _task) = start(hello(), 10).await;
        let mut idle = TcpStream::connect(addr).await.unwrap();
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), idle.read_to_end(&mut buf)).await;
        assert!(read.is_ok(), "the server kept an idle connection open");
    }

    /// Past `max_connections`, a new client waits until a slot frees up.
    #[tokio::test]
    async fn connection_limit_holds_new_clients_back() {
        let (addr, _stop, _task) = start(hello(), 1).await;
        let first = TcpStream::connect(addr).await.unwrap(); // takes the only slot
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut second = get(addr).await;
        let mut buf = [0u8; 64];
        let early = tokio::time::timeout(Duration::from_millis(300), second.read(&mut buf)).await;
        assert!(early.is_err(), "answered while over the limit");

        drop(first);
        let mut body = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), second.read_to_end(&mut body))
            .await
            .expect("served once a slot was free")
            .unwrap();
        assert!(String::from_utf8_lossy(&body).ends_with("hi"));
    }

    /// A request that never finishes cannot hold shutdown up forever.
    #[tokio::test]
    async fn shutdown_drain_is_bounded() {
        let stuck = Router::new().route(
            "/",
            axum::routing::get(std::future::pending::<&'static str>),
        );
        let (addr, stop, task) = start(stuck, 10).await;
        let _client = get(addr).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let begun = Instant::now();
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("drain must give up")
            .unwrap()
            .unwrap();
        assert!(begun.elapsed() >= DRAIN_TIMEOUT);
    }

    /// The redirect listener runs on the shared accept loop, so an idle
    /// client is dropped there too.
    #[tokio::test]
    async fn redirect_listener_drops_idle_connections() {
        let redirect = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let main = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let r = Redirect::new(redirect, "https://ping.example.com").unwrap();
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(serve(
            hello(),
            ListenMode::Tcp(main),
            Some(r),
            10,
            async {
                let _ = rx.await;
            },
            || {},
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut idle = TcpStream::connect(redirect).await.unwrap();
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(5), idle.read_to_end(&mut buf)).await;
        assert!(
            read.is_ok(),
            "the redirect listener kept an idle connection open"
        );
    }
}
