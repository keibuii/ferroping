//! ferroping-loadgen: create many checks, then hammer their ping URLs.
//!
//! ```text
//! ferroping-loadgen setup --base http://host:8000 --api-key KEY --count 100000 --out ids.txt
//! ferroping-loadgen run   --base http://host:8000 --ids ids.txt --concurrency 64 --duration 30
//! ferroping-loadgen run   ... --flip-checks 100   # the first 100 checks flip up/down
//! ferroping-loadgen run   ... --body-bytes 200    # POST pings with a 200-byte body
//! ferroping-loadgen warmup --base ... --ids ids.txt   # one accepted ping per check
//! ferroping-loadgen flips --base ... --api-key KEY --duration 300   # timed flips
//! ferroping-loadgen reads --base ... --api-key KEY --duration 60    # GET .../pings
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
        /// Send each ping as a POST with a body of this many bytes (0 = GET, no body).
        #[arg(long, default_value_t = 0)]
        body_bytes: usize,
        #[arg(long)]
        insecure: bool,
    },
    /// Ping every id exactly once with a success ping (a 503 is retried until
    /// it is accepted), as fast as the server takes them. On new checks each
    /// ping is a `new -> up` flip: `run.sh` uses this to get that one-time
    /// burst over with before it measures (`WARMUP=1`).
    Warmup {
        #[arg(long)]
        base: Url,
        #[arg(long)]
        ids: std::path::PathBuf,
        #[arg(long, default_value_t = 64)]
        concurrency: usize,
        #[arg(long)]
        insecure: bool,
    },
    /// Flip latency: create a few checks of its own, then flip them one at a
    /// time (`/fail`, then a success ping, ...) at random moments, and time each
    /// flip from sending its ping to the moment `GET /api/v1/checks/{id}/flips`
    /// shows it (so it is committed to the database). Meant to run beside a
    /// steady `run` load, so flips land before, during and after merges.
    Flips {
        #[arg(long)]
        base: Url,
        #[arg(long)]
        api_key: String,
        /// Seconds.
        #[arg(long, default_value_t = 300)]
        duration: u64,
        /// Mean gap between two flips, in milliseconds; each gap is drawn
        /// uniformly from half to 1.5 times this, so flips fall at every phase
        /// of the writer's merge cycle.
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// How many checks to create and take turns flipping.
        #[arg(long, default_value_t = 5)]
        checks: usize,
        /// How often to poll the flip list, in milliseconds (the resolution).
        #[arg(long, default_value_t = 5)]
        poll_ms: u64,
        /// Write every sample (`second_since_start latency_ms`) to this file.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        #[arg(long)]
        insecure: bool,
    },
    /// Read path: `GET /api/v1/checks/{id}/pings?limit=L` on random checks,
    /// back to back on each connection, for a fixed duration.
    Reads {
        #[arg(long)]
        base: Url,
        #[arg(long)]
        api_key: String,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Seconds.
        #[arg(long, default_value_t = 60)]
        duration: u64,
        /// `limit` of each request (the API caps it at 100).
        #[arg(long, default_value_t = 100)]
        limit: u32,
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
    body_bytes: usize,
) -> anyhow::Result<()> {
    // A fixed printable body, like the tail of a job's log. One shared copy:
    // `Bytes` clones are cheap reference-count bumps.
    let body = Bytes::from(
        (0..body_bytes)
            .map(|i| b'a' + (i % 26) as u8)
            .collect::<Vec<u8>>(),
    );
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
        let (target, ids, stop, errors, next_fail, body) = (
            target.clone(),
            ids.clone(),
            stop.clone(),
            errors.clone(),
            next_fail.clone(),
            body.clone(),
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
                let req = if body.is_empty() {
                    Request::get(path)
                        .header("host", &host)
                        .body(Full::new(Bytes::new()))
                } else {
                    Request::post(path)
                        .header("host", &host)
                        .header("content-type", "text/plain")
                        .body(Full::new(body.clone()))
                }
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

/// One success ping per id; a 503 (queue full) is retried after a short pause,
/// so every id ends up accepted exactly once. Any other answer is an error.
async fn warmup(target: Target, ids: Vec<String>, concurrency: usize) -> anyhow::Result<()> {
    let ids = Arc::new(ids);
    let next = Arc::new(AtomicU64::new(0));
    let retries = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..concurrency.max(1) {
        let (target, ids, next, retries) =
            (target.clone(), ids.clone(), next.clone(), retries.clone());
        tasks.push(tokio::spawn(async move {
            let host = target.host();
            let mut conn = Conn::new(&target);
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed) as usize;
                let Some(id) = ids.get(i) else { break };
                loop {
                    let req = Request::get(format!("/ping/{id}"))
                        .header("host", &host)
                        .body(Full::new(Bytes::new()))?;
                    match conn.fetch(req).await?.0 {
                        200 => break,
                        503 => {
                            retries.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        s => bail!("warm-up ping answered {s}"),
                    }
                }
            }
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }
    println!("warmup_pings  {}", ids.len());
    println!("warmup_503s   {}", retries.load(Ordering::Relaxed));
    println!("warmup_send_s {:.1}", started.elapsed().as_secs_f64());
    Ok(())
}

/// Reads an id file: one ping key per line.
fn read_ids(path: &std::path::Path) -> anyhow::Result<Vec<String>> {
    let ids: Vec<String> = std::fs::read_to_string(path)?
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if ids.is_empty() {
        bail!("no ids");
    }
    Ok(ids)
}

/// A tiny xorshift generator: enough to spread flips and reads at random,
/// without a dependency. Not for anything that needs real randomness.
struct Rng(u64);

impl Rng {
    fn seeded(salt: u64) -> Rng {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        // `| 1`: xorshift stays at 0 forever if it starts there.
        Rng((t ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Uniform in `0..n` (n > 0; the modulo bias is negligible here).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One keep-alive connection that reconnects when the server closed it (an
/// idle connection is closed after the server's header timeout).
struct Conn {
    target: Target,
    send: Option<SendRequest<Full<Bytes>>>,
}

impl Conn {
    fn new(target: &Target) -> Conn {
        Conn {
            target: target.clone(),
            send: None,
        }
    }

    /// Send one request and read the whole answer: (status, body). A request
    /// the old connection could not take (closed) is sent again on a new one;
    /// `try_send_request` hands it back, so it was never sent twice.
    async fn fetch(&mut self, req: Request<Full<Bytes>>) -> anyhow::Result<(u16, Bytes)> {
        let mut req = req;
        for _ in 0..2 {
            let mut send = match self.send.take() {
                Some(s) => s,
                None => self.target.connect().await?,
            };
            // `ready` waits until the previous exchange is fully finished; it
            // fails if the connection is closed.
            if send.ready().await.is_err() {
                continue;
            }
            match send.try_send_request(req).await {
                Ok(res) => {
                    let status = res.status().as_u16();
                    let body = res.into_body().collect().await?.to_bytes();
                    self.send = Some(send);
                    return Ok((status, body));
                }
                Err(mut e) => match e.take_message() {
                    Some(r) => req = r,
                    None => return Err(e.into_error().into()),
                },
            }
        }
        bail!("could not send a request on a fresh connection")
    }
}

/// The first JSON string value of `field` in `text` (good enough for the API's
/// own flat answers; no JSON library needed).
fn json_str<'a>(text: &'a str, field: &str) -> Option<&'a str> {
    let key = format!("\"{field}\":\"");
    text.split(key.as_str()).nth(1)?.split('"').next()
}

/// Exact quantile of a list of samples (sorts it).
fn exact_quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() as f64 * q).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[i]
}

struct FlipsOpts {
    duration: Duration,
    interval: Duration,
    checks: usize,
    poll: Duration,
    out: Option<std::path::PathBuf>,
}

async fn flips(target: Target, api_key: &str, o: FlipsOpts) -> anyhow::Result<()> {
    let host = target.host();
    let auth = format!("Bearer {api_key}");
    // Two connections: pings go on one, the polling of the flip list on the
    // other, so a slow poll never delays the ping that starts the clock.
    let mut ping_conn = Conn::new(&target);
    let mut api = Conn::new(&target);

    // Checks of our own (not in the ping load's id list): (public id, ping key).
    let mut checks = Vec::new();
    for i in 0..o.checks {
        let body = format!(
            r#"{{"name":"flipwatch-{i}","schedule":{{"kind":"period","period_secs":3600}},"grace_secs":600}}"#
        );
        let req = Request::post("/api/v1/checks")
            .header("host", &host)
            .header("authorization", &auth)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body)))?;
        let (status, bytes) = api.fetch(req).await?;
        let text = String::from_utf8_lossy(&bytes);
        if status != 201 {
            bail!("create failed: {status} {text}");
        }
        let id = json_str(&text, "id").context("no id")?.to_string();
        let key = json_str(&text, "ping_key")
            .context("no ping_key")?
            .to_string();
        checks.push((id, key));
    }
    // The next ping per check: `/fail` first (new -> down), then success
    // (down -> up), and so on. Every ping is a flip.
    let mut fail_next = vec![true; checks.len()];
    // The newest flip's `at` per check, as last seen: a different value means
    // a new flip row is visible.
    let mut seen: Vec<Option<String>> = vec![None; checks.len()];

    let mut rng = Rng::seeded(7);
    let mut samples: Vec<(f64, f64)> = Vec::new(); // (seconds since start, latency ms)
    let mut ping_ms: Vec<f64> = Vec::new();
    let (mut timeouts, mut ping_errors) = (0u64, 0u64);
    let started = Instant::now();
    let mut round = 0usize;
    while started.elapsed() < o.duration {
        let half = o.interval.as_millis() as u64 / 2;
        let gap = Duration::from_millis(half + rng.below(2 * half.max(1)));
        tokio::time::sleep(gap).await;

        let c = round % checks.len();
        round += 1;
        let (id, key) = &checks[c];
        let path = if fail_next[c] {
            format!("/ping/{key}/fail")
        } else {
            format!("/ping/{key}")
        };
        let req = Request::get(path)
            .header("host", &host)
            .body(Full::new(Bytes::new()))?;
        let t0 = Instant::now();
        let (status, _) = ping_conn.fetch(req).await?;
        ping_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if status != 200 {
            // A 503 (queue full) flips nothing: retry this state next round.
            ping_errors += 1;
            continue;
        }
        fail_next[c] = !fail_next[c];

        let deadline = t0 + Duration::from_secs(30);
        loop {
            let req = Request::get(format!("/api/v1/checks/{id}/flips?limit=1"))
                .header("host", &host)
                .header("authorization", &auth)
                .body(Full::new(Bytes::new()))?;
            let (status, bytes) = api.fetch(req).await?;
            if status == 200 {
                let text = String::from_utf8_lossy(&bytes);
                let at = json_str(&text, "at").map(str::to_string);
                if at.is_some() && at != seen[c] {
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    samples.push(((t0 - started).as_secs_f64(), ms));
                    seen[c] = at;
                    break;
                }
            }
            if Instant::now() > deadline {
                timeouts += 1;
                break;
            }
            tokio::time::sleep(o.poll).await;
        }
    }

    if let Some(path) = &o.out {
        let lines: Vec<String> = samples
            .iter()
            .map(|(t, ms)| format!("{t:.3} {ms:.1}"))
            .collect();
        std::fs::write(path, lines.join("\n") + "\n")?;
    }
    let mut lat: Vec<f64> = samples.iter().map(|s| s.1).collect();
    lat.sort_by(f64::total_cmp);
    ping_ms.sort_by(f64::total_cmp);
    println!("flips         {}", lat.len());
    println!("timeouts      {timeouts} (not visible within 30 s)");
    println!("ping_not_200  {ping_errors}");
    println!(
        "ping rtt      p50 {:.1} ms  p99 {:.1} ms  max {:.1} ms",
        exact_quantile(&ping_ms, 0.5),
        exact_quantile(&ping_ms, 0.99),
        ping_ms.last().copied().unwrap_or(f64::NAN)
    );
    println!(
        "flip visible  min {:.1} ms  p50 {:.1} ms  p90 {:.1} ms  p99 {:.1} ms  max {:.1} ms (poll every {} ms)",
        lat.first().copied().unwrap_or(f64::NAN),
        exact_quantile(&lat, 0.5),
        exact_quantile(&lat, 0.9),
        exact_quantile(&lat, 0.99),
        lat.last().copied().unwrap_or(f64::NAN),
        o.poll.as_millis()
    );
    Ok(())
}

/// Every check's public id, through the paged `GET /api/v1/checks`.
async fn list_check_ids(target: &Target, auth: &str) -> anyhow::Result<Vec<String>> {
    let host = target.host();
    let mut conn = Conn::new(target);
    let mut ids = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let path = match &after {
            None => "/api/v1/checks?limit=500".to_string(),
            Some(a) => format!("/api/v1/checks?limit=500&after={a}"),
        };
        let req = Request::get(path)
            .header("host", &host)
            .header("authorization", auth)
            .body(Full::new(Bytes::new()))?;
        let (status, bytes) = conn.fetch(req).await?;
        let text = String::from_utf8_lossy(&bytes);
        if status != 200 {
            bail!("list failed: {status} {text}");
        }
        // Each check object starts with its id: `{"id":"..."`.
        ids.extend(
            text.split(r#"{"id":""#)
                .skip(1)
                .filter_map(|s| s.split('"').next())
                .map(str::to_string),
        );
        after = json_str(&text, "next").map(str::to_string);
        if after.is_none() {
            return Ok(ids);
        }
    }
}

async fn reads(
    target: Target,
    api_key: String,
    concurrency: usize,
    duration: Duration,
    limit: u32,
) -> anyhow::Result<()> {
    let auth = format!("Bearer {api_key}");
    let ids = Arc::new(list_check_ids(&target, &auth).await?);
    if ids.is_empty() {
        bail!("no checks");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut tasks = Vec::new();
    for w in 0..concurrency {
        let (target, ids, stop, auth) = (target.clone(), ids.clone(), stop.clone(), auth.clone());
        tasks.push(tokio::spawn(async move {
            let mut hist = Histogram::new();
            let (mut ok, mut other, mut bytes, mut rows) = (0u64, 0u64, 0u64, 0u64);
            let mut rng = Rng::seeded(w as u64 + 1);
            let host = target.host();
            let mut conn = Conn::new(&target);
            while !stop.load(Ordering::Relaxed) {
                let id = &ids[rng.below(ids.len() as u64) as usize];
                let req = Request::get(format!("/api/v1/checks/{id}/pings?limit={limit}"))
                    .header("host", &host)
                    .header("authorization", &auth)
                    .body(Full::new(Bytes::new()))?;
                let t0 = Instant::now();
                let (status, body) = conn.fetch(req).await?;
                hist.record(t0.elapsed());
                if status == 200 {
                    ok += 1;
                    bytes += body.len() as u64;
                    // One `"kind":` per ping in the answer.
                    rows += body.windows(7).filter(|w| w == b"\"kind\":").count() as u64;
                } else {
                    other += 1;
                }
            }
            anyhow::Ok((hist, ok, other, bytes, rows))
        }));
    }
    let started = Instant::now();
    tokio::time::sleep(duration).await;
    stop.store(true, Ordering::Relaxed);
    let elapsed = started.elapsed().as_secs_f64();
    let mut hist = Histogram::new();
    let (mut ok, mut other, mut bytes, mut rows) = (0u64, 0u64, 0u64, 0u64);
    for t in tasks {
        let (h, o, x, b, r) = t.await??;
        hist.merge(&h);
        ok += o;
        other += x;
        bytes += b;
        rows += r;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!("checks        {}", ids.len());
    println!("reads         {ok} ok, {other} not 200");
    println!("reads/s       {:.0}", ok as f64 / elapsed);
    println!("p50           {:.2} ms", ms(hist.quantile(0.50)));
    println!("p99           {:.2} ms", ms(hist.quantile(0.99)));
    println!("p99.9         {:.2} ms", ms(hist.quantile(0.999)));
    println!(
        "per answer    {:.1} pings, {:.0} bytes",
        rows as f64 / ok.max(1) as f64,
        bytes as f64 / ok.max(1) as f64
    );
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
            body_bytes,
            insecure,
        } => {
            run(
                Target::new(base, insecure)?,
                read_ids(&ids)?,
                concurrency,
                Duration::from_secs(duration),
                rate,
                flip_checks,
                body_bytes,
            )
            .await
        }
        Cmd::Warmup {
            base,
            ids,
            concurrency,
            insecure,
        } => warmup(Target::new(base, insecure)?, read_ids(&ids)?, concurrency).await,
        Cmd::Flips {
            base,
            api_key,
            duration,
            interval_ms,
            checks,
            poll_ms,
            out,
            insecure,
        } => {
            flips(
                Target::new(base, insecure)?,
                &api_key,
                FlipsOpts {
                    duration: Duration::from_secs(duration),
                    interval: Duration::from_millis(interval_ms),
                    checks: checks.max(1),
                    poll: Duration::from_millis(poll_ms.max(1)),
                    out,
                },
            )
            .await
        }
        Cmd::Reads {
            base,
            api_key,
            concurrency,
            duration,
            limit,
            insecure,
        } => {
            reads(
                Target::new(base, insecure)?,
                api_key,
                concurrency,
                Duration::from_secs(duration),
                limit,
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
