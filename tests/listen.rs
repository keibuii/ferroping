//! End-to-end tests for the listen modes (plain TCP is covered by every other test).
mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ferroping::app;
use ferroping::common::clock::SystemClock;
use ferroping::http::server::{ListenMode, Redirect, serve};
use tokio::sync::oneshot;

fn free_addr() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

async fn start(
    mode: ListenMode,
    redirect: Option<Redirect>,
) -> (tempfile::TempDir, oneshot::Sender<()>, uuid::Uuid) {
    ferroping::install_crypto_provider();
    let dir = tempfile::tempdir().unwrap();
    let cfg = common::test_config(&dir);
    let (router, state, _bg) = app::build(cfg, Arc::new(SystemClock)).await.unwrap();
    let check = ferroping::domain::model::Check::new(
        uuid::Uuid::new_v4(),
        uuid::Uuid::new_v4(),
        "c",
        ferroping::domain::schedule::period_secs(60),
        chrono::Duration::seconds(10),
        chrono::Utc::now(),
    );
    // Pings address the check by its secret key.
    let key = check.ping_key;
    ferroping::db::checks::insert(&state.pool, &check)
        .await
        .unwrap();
    state.registry.insert(check);
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        serve(
            router,
            mode,
            redirect,
            100,
            async {
                let _ = rx.await;
            },
            || {},
        )
        .await
        .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    (dir, tx, key)
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_serves_ping() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let sock_dir = tempfile::tempdir().unwrap();
    let path = sock_dir.path().join("f.sock");
    // A socket file left behind by a previous run must be replaced.
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    let mode = ListenMode::Unix {
        path: path.clone(),
        mode: None,
    };
    let (_d, _stop, key) = start(mode, None).await;
    let mut s = tokio::net::UnixStream::connect(&path).await.unwrap();
    s.write_all(
        format!("GET /ping/{key} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.ends_with("OK"), "{out}");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_gets_the_configured_mode() {
    use std::os::unix::fs::PermissionsExt;
    for want in [0o660, 0o600, 0o666] {
        let sock_dir = tempfile::tempdir().unwrap();
        let path = sock_dir.path().join("f.sock");
        let mode = ListenMode::Unix {
            path: path.clone(),
            mode: Some(want),
        };
        let (_d, _stop, _key) = start(mode, None).await;
        let got = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(got, want, "mode {got:o}, want {want:o}");
        // Still serves: the mode change did not break the listener.
        tokio::net::UnixStream::connect(&path).await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_refuses_to_delete_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("important.txt");
    std::fs::write(&path, b"keep me").unwrap();
    let router = axum::Router::new();
    let err = serve(
        router,
        ListenMode::Unix {
            path: path.clone(),
            mode: Some(0o660),
        },
        None,
        100,
        async {},
        || {},
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not a socket"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
}

#[test]
fn listen_mode_from_config() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = common::test_config(&dir);
    cfg.listen = "0.0.0.0:7464".into();
    assert!(matches!(
        ListenMode::from_config(&cfg).unwrap(),
        ListenMode::Tcp(_)
    ));
    cfg.listen = "unix:/run/f.sock".into();
    assert!(
        matches!(ListenMode::from_config(&cfg).unwrap(), ListenMode::Unix { path, mode: None } if path == std::path::Path::new("/run/f.sock"))
    );
    cfg.unix_socket_mode = Some("660".into());
    assert!(matches!(
        ListenMode::from_config(&cfg).unwrap(),
        ListenMode::Unix {
            mode: Some(0o660),
            ..
        }
    ));
    cfg.unix_socket_mode = None;
    cfg.listen = "nonsense".into();
    assert!(ListenMode::from_config(&cfg).is_err());
    cfg.listen = "0.0.0.0:443".into();
    cfg.tls_cert = Some("c.pem".into());
    assert!(ListenMode::from_config(&cfg).is_err(), "cert without key");
    cfg.tls_key = Some("k.pem".into());
    assert!(matches!(
        ListenMode::from_config(&cfg).unwrap(),
        ListenMode::TlsFiles { .. }
    ));
    cfg.acme_domains = vec!["a.example.com".into()];
    assert!(
        ListenMode::from_config(&cfg).is_err(),
        "files and acme are exclusive"
    );
    cfg.tls_cert = None;
    cfg.tls_key = None;
    assert!(matches!(
        ListenMode::from_config(&cfg).unwrap(),
        ListenMode::Acme { .. }
    ));
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_files_serve_ping() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();
    let addr = free_addr();
    let (_d, _stop, key) = start(
        ListenMode::TlsFiles {
            addr,
            cert: cert_path,
            key: key_path,
        },
        None,
    )
    .await;

    // The protocol is picked from ALPN: check both.
    for (h1_only, want) in [
        (false, reqwest::Version::HTTP_2),
        (true, reqwest::Version::HTTP_11),
    ] {
        let mut builder = reqwest::Client::builder().tls_danger_accept_invalid_certs(true);
        if h1_only {
            builder = builder.http1_only();
        }
        let res = builder
            .build()
            .unwrap()
            .get(format!("https://localhost:{}/ping/{key}", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.version(), want);
        assert_eq!(res.text().await.unwrap(), "OK");
    }
}

/// A client that offers a post-quantum key exchange gets one. This is why the crypto
/// provider is `aws-lc-rs`: with `ring` the handshake would silently fall back to a
/// classic group.
#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_negotiates_post_quantum_key_exchange() {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();
    let addr = free_addr();
    let (_d, _stop, _key) = start(
        ListenMode::TlsFiles {
            addr,
            cert: cert_path,
            key: key_path,
        },
        None,
    )
    .await;

    // reqwest does not expose the key exchange group, so do the handshake with rustls.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect("localhost".try_into().unwrap(), tcp)
        .await
        .unwrap();
    let (_, conn) = tls.get_ref();
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        rustls::NamedGroup::X25519MLKEM768
    );
}

#[tokio::test]
async fn redirect_listener_returns_308() {
    let addr = free_addr();
    let redirect = free_addr();
    let target = Redirect::new(redirect, "https://ping.example.com/").unwrap();
    let (_d, _stop, _id) = start(ListenMode::Tcp(addr), Some(target)).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    // The Location comes from base_url, never from the client's Host header.
    let res = client
        .get(format!("http://{redirect}/ping/abc?x=1"))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 308);
    assert_eq!(
        res.headers()["location"],
        "https://ping.example.com/ping/abc?x=1"
    );
}

/// A port conflict on the redirect listener stops startup with an error
/// instead of being lost in a background task.
#[tokio::test]
async fn redirect_bind_failure_is_an_error() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let redirect = Redirect::new(taken.local_addr().unwrap(), "https://ping.example.com").unwrap();
    let err = serve(
        axum::Router::new(),
        ListenMode::Tcp(free_addr()),
        Some(redirect),
        100,
        std::future::pending::<()>(),
        || {},
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("redirect"), "{err}");
}

#[test]
fn redirect_target_comes_from_base_url() {
    let a = free_addr();
    let to = |base: &str| Redirect::new(a, base).map(|r| r.to);
    assert_eq!(
        to("https://ping.example.com").unwrap(),
        "https://ping.example.com"
    );
    assert_eq!(
        to("https://Ping.Example.com:8443/x/").unwrap(),
        "https://Ping.Example.com:8443"
    );
    assert_eq!(to("https://u:p@[::1]:8443").unwrap(), "https://[::1]:8443");
    assert!(to("http://ping.example.com").is_err(), "must be https");
    assert!(to("https:///path").is_err(), "no host");
}
