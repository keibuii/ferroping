//! The client side of `ferroping healthcheck`: a tiny probe that container runtimes
//! run (Docker `HEALTHCHECK`), because the `scratch` image has no curl or shell.
//!
//! What it checks depends on how the server listens (see [`target_for`]):
//! - TCP: `GET http://<addr>/livez`. An unspecified bind address (`0.0.0.0`, `::`)
//!   is probed through loopback.
//! - Unix socket: `GET /livez` over the socket, HTTP/1.
//! - TLS (files or ACME): only a TCP connect to the TLS port, with no handshake.
//!   That proves the process is accepting connections, which is what liveness
//!   needs, and it avoids shipping a client that skips certificate checks.
//!
//! It never opens the database, takes locks or creates files, so it is safe to run
//! next to a server that is stuck or out of disk.
//!
//! Rust concepts shown here:
//! - an `enum` for "what to probe", so the choice is a pure, unit-testable function;
//! - a generic function over `AsyncRead + AsyncWrite`, shared by TCP and unix sockets;
//! - `tokio::time::timeout` bounding a whole async operation;
//! - `hyper::client::conn::http1`: one connection, one request, no pool.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Uri, header};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};

use crate::common::config::Config;
use crate::http::server::ListenMode;

/// Total time for one probe. Below Docker's 5 s `HEALTHCHECK --timeout`, so we
/// report our own error instead of being killed.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// What the probe should do for a given listen mode.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// `GET <url>` over plain HTTP.
    Http(String),
    /// `GET /livez` over a unix socket.
    Unix(PathBuf),
    /// Only open a TCP connection (TLS listeners).
    Connect(SocketAddr),
}

/// The default probe target for `mode`.
pub fn target_for(mode: &ListenMode) -> Target {
    match mode {
        ListenMode::Tcp(addr) => Target::Http(format!("http://{}/livez", dial_addr(*addr))),
        ListenMode::Unix { path, .. } => Target::Unix(path.clone()),
        ListenMode::TlsFiles { addr, .. } | ListenMode::Acme { addr, .. } => {
            Target::Connect(dial_addr(*addr))
        }
    }
}

/// The address to dial for a bind address: a specific IP as is, an unspecified one
/// (`0.0.0.0`, `::`) as loopback of the same family.
fn dial_addr(bind: SocketAddr) -> SocketAddr {
    let ip = match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, bind.port())
}

/// Probe the server described by `cfg`, or `url_override` when given.
pub async fn run(cfg: &Config, url_override: Option<&str>) -> Result<(), String> {
    if let Some(url) = url_override {
        return probe(url).await;
    }
    let mode = ListenMode::from_config(cfg).map_err(|e| format!("{e:#}"))?;
    match target_for(&mode) {
        Target::Http(url) => probe(&url).await,
        Target::Unix(path) => probe_unix(&path, "/livez").await,
        Target::Connect(addr) => connect_only(addr).await,
    }
}

/// `GET url` (http:// only); `Ok` for a 2xx answer.
pub async fn probe(url: &str) -> Result<(), String> {
    if url.starts_with("https://") {
        return Err("https:// URLs are not supported by the healthcheck probe; \
                    use an http:// URL (the probe sends no secrets)"
            .into());
    }
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("invalid URL {url:?}: {e}"))?;
    if uri.scheme_str() != Some("http") {
        return Err(format!("URL {url:?} must start with http://"));
    }
    // `Uri::host` keeps the brackets of an IPv6 literal ("[::1]"), which the resolver
    // rejects; strip them for connecting but keep them in the Host header.
    let host = uri.host().ok_or("URL has no host")?.to_string();
    let bare = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = uri.port_u16().unwrap_or(80);
    let path = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    within_timeout(async {
        let stream = TcpStream::connect((bare.as_str(), port))
            .await
            .map_err(|e| format!("cannot connect to {bare}:{port}: {e}"))?;
        get(stream, &format!("{host}:{port}"), &path).await
    })
    .await
}

/// `GET path` over the unix socket at `socket`.
pub async fn probe_unix(socket: &Path, path: &str) -> Result<(), String> {
    within_timeout(async {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
        get(stream, "localhost", path).await
    })
    .await
}

async fn connect_only(addr: SocketAddr) -> Result<(), String> {
    within_timeout(async {
        TcpStream::connect(addr)
            .await
            .map(|_| ())
            .map_err(|e| format!("cannot connect to {addr}: {e}"))
    })
    .await
}

async fn within_timeout(f: impl Future<Output = Result<(), String>>) -> Result<(), String> {
    tokio::time::timeout(PROBE_TIMEOUT, f)
        .await
        .unwrap_or_else(|_| Err(format!("timed out after {}s", PROBE_TIMEOUT.as_secs())))
}

/// Send one `GET` over an already open stream and require a 2xx status.
async fn get<S>(stream: S, host: &str, path: &str) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| format!("HTTP handshake failed: {e}"))?;
    // The connection object does the actual I/O; it must be polled on its own task.
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::get(path)
        .header(header::HOST, host)
        .body(Body::empty())
        .map_err(|e| format!("bad request: {e}"))?;
    let res = sender
        .send_request(req)
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if res.status().is_success() {
        Ok(())
    } else {
        Err(format!("unhealthy: HTTP {}", res.status().as_u16()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(s: &str) -> Target {
        target_for(&ListenMode::Tcp(s.parse().unwrap()))
    }

    #[test]
    fn unspecified_bind_probes_loopback() {
        assert_eq!(
            tcp("0.0.0.0:7464"),
            Target::Http("http://127.0.0.1:7464/livez".into())
        );
        assert_eq!(
            tcp("[::]:9000"),
            Target::Http("http://[::1]:9000/livez".into())
        );
    }

    #[test]
    fn specific_bind_is_probed_as_is() {
        assert_eq!(
            tcp("10.1.2.3:7464"),
            Target::Http("http://10.1.2.3:7464/livez".into())
        );
        assert_eq!(
            tcp("[fd00::5]:7464"),
            Target::Http("http://[fd00::5]:7464/livez".into())
        );
    }

    #[test]
    fn unix_and_tls_modes() {
        assert_eq!(
            target_for(&ListenMode::Unix {
                path: "/run/f.sock".into(),
                mode: None,
            }),
            Target::Unix("/run/f.sock".into())
        );
        let tls = ListenMode::TlsFiles {
            addr: "0.0.0.0:8443".parse().unwrap(),
            cert: "c".into(),
            key: "k".into(),
        };
        assert_eq!(
            target_for(&tls),
            Target::Connect("127.0.0.1:8443".parse().unwrap())
        );
    }
}
