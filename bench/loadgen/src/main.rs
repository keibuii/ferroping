//! ferroping-loadgen: create many checks, then hammer their ping URLs.
//!
//! ```text
//! ferroping-loadgen setup --base http://host:8000 --api-key KEY --count 100000 --out ids.txt
//! ferroping-loadgen run   --base http://host:8000 --ids ids.txt --concurrency 64 --duration 30
//! ferroping-loadgen run   ... --flip-checks 100   # the first 100 checks flip up/down
//! ```
//!
//! Each worker owns one keep-alive HTTP/1.1 connection and sends requests back
//! to back, so the generator itself stays cheap.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use url::Url;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create checks through the REST API and write their ping keys to a file
    /// (one per line; the file keeps its `ids` name in the CLI).
    Setup {
        #[arg(long)]
        base: Url,
        #[arg(long)]
        api_key: String,
        #[arg(long, default_value_t = 100_000)]
        count: usize,
        #[arg(long, default_value_t = 32)]
        concurrency: usize,
        #[arg(long)]
        out: std::path::PathBuf,
        #[arg(long)]
        insecure: bool,
    },
    /// Send pings round-robin over the ids for a fixed duration.
    Run {
        #[arg(long)]
        base: Url,
        #[arg(long)]
        ids: std::path::PathBuf,
        #[arg(long, default_value_t = 64)]
        concurrency: usize,
        /// Seconds.
        #[arg(long, default_value_t = 30)]
        duration: u64,
        /// Target total requests per second (0 = as fast as possible). A paced
        /// run shows whether a rate is sustainable without any 503s.
        #[arg(long, default_value_t = 0)]
        rate: u64,
        /// Requests that land on one of the first F ids alternate `/ping/{key}/fail`
        /// and `/ping/{key}`, so each of them flips its check (down, then up).
        /// Exercises the writer's flip path under load. 0 = plain pings only.
        #[arg(long, default_value_t = 0)]
        flip_checks: usize,
        #[arg(long)]
        insecure: bool,
    },
}

/// Accepts any certificate: benchmarks use self-signed ones.
#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Clone)]
struct Target {
    url: Url,
    tls: Option<tokio_rustls::TlsConnector>,
}

impl Target {
    fn new(url: Url, insecure: bool) -> anyhow::Result<Target> {
        let tls = match url.scheme() {
            "http" => None,
            "https" => {
                if !insecure {
                    bail!(
                        "https targets need --insecure (benchmarks use self-signed certificates)"
                    );
                }
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let config = rustls::ClientConfig::builder_with_provider(provider.clone())
                    .with_safe_default_protocol_versions()?
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
                    .with_no_client_auth();
                Some(tokio_rustls::TlsConnector::from(Arc::new(config)))
            }
            s => bail!("unsupported scheme {s}"),
        };
        Ok(Target { url, tls })
    }

    fn host(&self) -> String {
        self.url.host_str().unwrap_or("localhost").to_string()
    }

    async fn connect(&self) -> anyhow::Result<SendRequest<Full<Bytes>>> {
        let host = self.host();
        let port = self.url.port_or_known_default().unwrap_or(80);
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
            .await
            .with_context(|| format!("connecting to {host}:{port}"))?;
        tcp.set_nodelay(true)?;
        match &self.tls {
            None => handshake(tcp).await,
            Some(c) => {
                let name = rustls::pki_types::ServerName::try_from(host)?;
                handshake(c.connect(name, tcp).await?).await
            }
        }
    }
}

async fn handshake<IO>(io: IO) -> anyhow::Result<SendRequest<Full<Bytes>>>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(conn);
    Ok(send)
}

/// Latency histogram with 10 µs buckets up to 1 s, plus an overflow bucket.
struct Histogram {
    buckets: Vec<u64>,
}

impl Histogram {
    const BUCKET_US: u64 = 10;
    const N: usize = 100_001;

    fn new() -> Self {
        Histogram {
            buckets: vec![0; Self::N],
        }
    }
    fn record(&mut self, d: Duration) {
        let i = ((d.as_micros() as u64) / Self::BUCKET_US).min(Self::N as u64 - 1) as usize;
        self.buckets[i] += 1;
    }
    fn merge(&mut self, other: &Histogram) {
        for (a, b) in self.buckets.iter_mut().zip(&other.buckets) {
            *a += b;
        }
    }
    fn quantile(&self, q: f64) -> Duration {
        let total: u64 = self.buckets.iter().sum();
        let target = ((total as f64) * q).ceil() as u64;
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= target && total > 0 {
                return Duration::from_micros((i as u64 + 1) * Self::BUCKET_US);
            }
        }
        Duration::ZERO
    }
}

async fn setup(
    target: Target,
    api_key: String,
    count: usize,
    concurrency: usize,
    out: std::path::PathBuf,
) -> anyhow::Result<()> {
    let next = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..concurrency {
        let (target, key, next) = (target.clone(), api_key.clone(), next.clone());
        tasks.push(tokio::spawn(async move {
            let mut ids = Vec::new();
            let mut send = target.connect().await?;
            let host = target.host();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                if i >= count {
                    break;
                }
                let body = format!(
                    r#"{{"name":"bench-{i}","schedule":{{"kind":"period","period_secs":3600}},"grace_secs":600}}"#
                );
                let req = Request::post("/api/v1/checks")
                    .header("host", &host)
                    .header("authorization", format!("Bearer {key}"))
                    .header("content-type", "application/json")
                    .body(Full::new(Bytes::from(body)))?;
                let res = send.send_request(req).await?;
                let status = res.status();
                let bytes = res.into_body().collect().await?.to_bytes();
                if status != 201 {
                    bail!("create failed: {status} {}", String::from_utf8_lossy(&bytes));
                }
                let text = String::from_utf8_lossy(&bytes);
                // Pings use the secret ping key, not the public id.
                let key = text
                    .split(r#""ping_key":""#)
                    .nth(1)
                    .and_then(|s| s.split('"').next())
                    .context("no ping_key in response")?
                    .to_string();
                ids.push(key);
            }
            anyhow::Ok(ids)
        }));
    }
    let mut all = Vec::with_capacity(count);
    for t in tasks {
        all.extend(t.await??);
    }
    std::fs::write(&out, all.join("\n"))?;
    eprintln!(
        "created {} checks in {:.1}s",
        all.len(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

async fn run(
    target: Target,
    ids: Vec<String>,
    concurrency: usize,
    duration: Duration,
    rate: u64,
    flip_checks: usize,
) -> anyhow::Result<()> {
    // Each worker sends at rate/concurrency; the schedule is absolute, so a slow
    // response is followed by a catch-up burst rather than lost requests.
    let per_worker = (rate > 0).then(|| Duration::from_secs_f64(concurrency as f64 / rate as f64));
    let ids = Arc::new(ids);
    let stop = Arc::new(AtomicBool::new(false));
    let errors = Arc::new(AtomicU64::new(0));
    // One toggle per flipping check, shared by all workers: several workers can
    // hit the same id, and the alternation must hold per check, not per worker.
    let flip_checks = flip_checks.min(ids.len());
    let next_fail: Arc<Vec<AtomicBool>> =
        Arc::new((0..flip_checks).map(|_| AtomicBool::new(true)).collect());
    let mut tasks = Vec::new();
    for w in 0..concurrency {
        let (target, ids, stop, errors, next_fail) = (
            target.clone(),
            ids.clone(),
            stop.clone(),
            errors.clone(),
            next_fail.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let mut hist = Histogram::new();
            let mut statuses = [0u64; 6]; // index = status / 100
            let host = target.host();
            let mut i = w;
            let mut send = None;
            let mut next_at = tokio::time::Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if let Some(gap) = per_worker {
                    tokio::time::sleep_until(next_at).await;
                    next_at += gap;
                }
                if send.is_none() {
                    match target.connect().await {
                        Ok(s) => send = Some(s),
                        Err(_) => {
                            errors.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    }
                }
                let s = send.as_mut().unwrap();
                let idx = i % ids.len();
                let id = &ids[idx];
                i += concurrency;
                // `fetch_xor(true)` flips the toggle and returns its old value.
                // The toggle advances when the request is sent, whatever the
                // answer: if this ping is lost (a 503), the next one to the same
                // check repeats the state it already has and flips nothing.
                let fail = next_fail
                    .get(idx)
                    .is_some_and(|t| t.fetch_xor(true, Ordering::Relaxed));
                let path = if fail {
                    format!("/ping/{id}/fail")
                } else {
                    format!("/ping/{id}")
                };
                let req = Request::get(path)
                    .header("host", &host)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let t0 = Instant::now();
                let res = match s.send_request(req).await {
                    Ok(r) => r,
                    Err(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                        send = None;
                        continue;
                    }
                };
                let status = res.status().as_u16();
                if res.into_body().collect().await.is_err() {
                    errors.fetch_add(1, Ordering::Relaxed);
                    send = None;
                    continue;
                }
                hist.record(t0.elapsed());
                statuses[(status / 100).min(5) as usize] += 1;
            }
            (hist, statuses)
        }));
    }
    let started = Instant::now();
    tokio::time::sleep(duration).await;
    stop.store(true, Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64();

    let mut hist = Histogram::new();
    let mut statuses = [0u64; 6];
    for t in tasks {
        let (h, s) = t.await?;
        hist.merge(&h);
        for (a, b) in statuses.iter_mut().zip(s) {
            *a += b;
        }
    }
    let total: u64 = statuses.iter().sum();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!("requests      {total}");
    println!("duration      {elapsed:.1}s");
    println!("req/s         {:.0}", total as f64 / elapsed);
    // Accepted pings: 503s are backpressure (writer queue full), not throughput.
    println!("2xx/s         {:.0}", statuses[2] as f64 / elapsed);
    println!("p50           {:.2} ms", ms(hist.quantile(0.50)));
    println!("p99           {:.2} ms", ms(hist.quantile(0.99)));
    println!("p99.9         {:.2} ms", ms(hist.quantile(0.999)));
    println!("2xx           {}", statuses[2]);
    println!("4xx           {}", statuses[4]);
    println!("5xx           {}", statuses[5]);
    println!("conn errors   {}", errors.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::Setup {
            base,
            api_key,
            count,
            concurrency,
            out,
            insecure,
        } => {
            setup(
                Target::new(base, insecure)?,
                api_key,
                count,
                concurrency,
                out,
            )
            .await
        }
        Cmd::Run {
            base,
            ids,
            concurrency,
            duration,
            rate,
            flip_checks,
            insecure,
        } => {
            let ids: Vec<String> = std::fs::read_to_string(&ids)?
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect();
            if ids.is_empty() {
                bail!("no ids");
            }
            run(
                Target::new(base, insecure)?,
                ids,
                concurrency,
                Duration::from_secs(duration),
                rate,
                flip_checks,
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_quantiles() {
        let mut h = Histogram::new();
        for us in 1..=1000 {
            h.record(Duration::from_micros(us * 10));
        }
        let p50 = h.quantile(0.5).as_micros();
        assert!((5000..=5020).contains(&p50), "{p50}");
        assert!(h.quantile(0.99).as_micros() >= 9900);
    }
}
