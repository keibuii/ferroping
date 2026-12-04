//! Operational endpoints: `/livez` (is the process up), `/readyz` (can it take
//! traffic; `/healthz` is an alias) and `/metrics` for Prometheus.
//!
//! Use `/livez` to decide on restarts and `/readyz` for load balancers. Do not
//! restart on a failing `/readyz` caused by a full disk: the pings queued in memory
//! would be lost. Bodies are fixed short strings and reveal nothing sensitive.
//! Unreadable check rows are deliberately not part of readiness; they show in
//! the `ferroping_checks_unreadable` metric.
//!
//! Rust concepts shown here:
//! - Handlers as plain `async fn`s whose return type implements `IntoResponse`
//!   (a `&'static str`, or a `(StatusCode, body)` tuple).
//! - `tokio::time::timeout` around a database call, so a stuck database makes
//!   the probe fail fast instead of hanging.
//! - `std::fmt::Write` and `writeln!` to build the Prometheus text in a `String`.

use std::fmt::Write;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::app::AppState;
use crate::common::metrics::KIND_LABELS;
use crate::http::rate_limit::secrets_match;

pub fn routes(metrics_enabled: bool) -> Router<AppState> {
    let r = Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/healthz", get(readyz));
    if metrics_enabled {
        r.route("/metrics", get(metrics))
    } else {
        r
    }
}

/// Liveness: the process is running and serving HTTP. No DB access, so it stays
/// green while the disk is full and a restart would only lose queued pings.
async fn livez() -> &'static str {
    "ok"
}

/// Readiness: can this instance do its job right now? Unreadable check rows are
/// deliberately not part of it: that gauge is set once at startup and never clears,
/// so one corrupt row would make the instance unready forever and a load balancer
/// would route no pings. They show in `ferroping_checks_unreadable` and the log.
async fn readyz(State(state): State<AppState>) -> Response {
    if state.writer_tx.is_closed() {
        return (StatusCode::SERVICE_UNAVAILABLE, "writer stopped").into_response();
    }
    // A database that answers SELECT 1 but rejects every write is not healthy.
    if state.metrics.writer_failing.load(Ordering::Relaxed) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "writer failing: pings are not being saved",
        )
            .into_response();
    }
    let ping = sqlx::query_scalar::<_, i64>("SELECT 1").fetch_one(&state.pool);
    match tokio::time::timeout(Duration::from_secs(1), ping).await {
        Ok(Ok(_)) => (StatusCode::OK, "ok").into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable").into_response(),
    }
}

async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    // With `metrics_token` set, only a scraper that presents it gets the numbers.
    if let Some(expected) = &state.cfg.metrics_token {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !given.is_some_and(|g| secrets_match(g, expected)) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "metrics token required",
            )
                .into_response();
        }
    }
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        render(&state).await,
    )
        .into_response()
}

fn counter(out: &mut String, name: &str, help: &str, value: u64) {
    let _ = writeln!(
        out,
        "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}"
    );
}

fn gauge_header(out: &mut String, name: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
}

/// The Prometheus text exposition of all metrics.
pub async fn render(state: &AppState) -> String {
    let m = &state.metrics;
    let load = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let mut out = String::with_capacity(2048);

    let _ = writeln!(
        out,
        "# HELP ferroping_pings_total Accepted pings by kind.\n# TYPE ferroping_pings_total counter"
    );
    for (i, label) in KIND_LABELS.iter().enumerate() {
        let _ = writeln!(
            out,
            "ferroping_pings_total{{kind=\"{label}\"}} {}",
            load(&m.pings_by_kind[i])
        );
    }
    counter(
        &mut out,
        "ferroping_pings_unknown_total",
        "Pings for unknown checks.",
        load(&m.pings_unknown_total),
    );
    counter(
        &mut out,
        "ferroping_pings_rejected_total",
        "Pings rejected because the write queue was full.",
        load(&m.pings_rejected_total),
    );
    counter(
        &mut out,
        "ferroping_writer_batches_total",
        "Committed write batches.",
        load(&m.writer_batches_total),
    );
    counter(
        &mut out,
        "ferroping_writer_events_total",
        "Events written.",
        load(&m.writer_events_total),
    );
    counter(
        &mut out,
        "ferroping_writer_errors_total",
        "Failed write batches.",
        load(&m.writer_errors_total),
    );
    let _ = writeln!(
        out,
        "# HELP ferroping_writer_batch_seconds_sum Time spent committing batches.\n# TYPE ferroping_writer_batch_seconds_sum counter\nferroping_writer_batch_seconds_sum {:.6}",
        load(&m.writer_batch_micros_sum) as f64 / 1e6
    );
    // Every batch is one observation, so the count equals the batch counter.
    // Together with `_sum` it gives the mean commit time: sum / count.
    let _ = writeln!(
        out,
        "# HELP ferroping_writer_batch_seconds_count Committed batches (the count for _sum).\n# TYPE ferroping_writer_batch_seconds_count counter\nferroping_writer_batch_seconds_count {}",
        load(&m.writer_batches_total)
    );
    counter(
        &mut out,
        "ferroping_schedule_errors_total",
        "Cron schedules that could not be evaluated (the check falls back to last ping + grace).",
        crate::common::metrics::SCHEDULE_ERRORS_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
    );
    counter(
        &mut out,
        "ferroping_merge_errors_total",
        "Failed merges of staged pings into the main ping table.",
        load(&m.merge_errors_total),
    );
    counter(
        &mut out,
        "ferroping_ping_number_conflicts_total",
        "Staged pings that replaced a stored ping with the same check and number.",
        load(&m.ping_number_conflicts_total),
    );
    counter(
        &mut out,
        "ferroping_notifications_sent_total",
        "Notifications delivered.",
        load(&m.notifications_sent_total),
    );
    counter(
        &mut out,
        "ferroping_notifications_retried_total",
        "Failed or rate-limited sends scheduled for another try.",
        load(&m.notifications_retried_total),
    );
    counter(
        &mut out,
        "ferroping_notifications_failed_total",
        "Notifications that failed after all retries.",
        load(&m.notifications_failed_total),
    );

    gauge_header(&mut out, "ferroping_checks", "Checks by status.");
    for (status, n) in state.registry.count_by_status() {
        let _ = writeln!(out, "ferroping_checks{{status=\"{status}\"}} {n}");
    }
    gauge_header(
        &mut out,
        "ferroping_checks_unreadable",
        "Check rows that could not be loaded at startup.",
    );
    let _ = writeln!(
        out,
        "ferroping_checks_unreadable {}",
        load(&m.checks_unreadable)
    );
    let depth = state.writer_tx.max_capacity() - state.writer_tx.capacity();
    gauge_header(
        &mut out,
        "ferroping_writer_queue_depth",
        "Events waiting for the writer.",
    );
    let _ = writeln!(out, "ferroping_writer_queue_depth {depth}");
    gauge_header(
        &mut out,
        "ferroping_writer_queued_bytes",
        "Ping body bytes waiting for the writer.",
    );
    let _ = writeln!(
        out,
        "ferroping_writer_queued_bytes {}",
        m.queued_bytes.load(std::sync::atomic::Ordering::Relaxed)
    );
    match crate::db::outbox::pending_count(&state.pool).await {
        Ok(pending) => {
            gauge_header(
                &mut out,
                "ferroping_outbox_pending",
                "Notifications waiting to be sent.",
            );
            let _ = writeln!(out, "ferroping_outbox_pending {pending}");
        }
        Err(_) => scrape_error(m),
    }
    // Rows waiting in `pings_new`: grows if merges keep failing. Omitted (never -1)
    // when the count errors or takes over a second, so a busy DB cannot stall a scrape.
    let staged =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM pings_new").fetch_one(&state.pool);
    match tokio::time::timeout(Duration::from_secs(1), staged).await {
        Ok(Ok(n)) => {
            gauge_header(
                &mut out,
                "ferroping_pings_staged",
                "Pings waiting in the staging table to be merged.",
            );
            let _ = writeln!(out, "ferroping_pings_staged {n}");
        }
        _ => scrape_error(m),
    }
    // Age of the oldest alert still waiting: the flip's time of the oldest pending
    // outbox row. Uses the injected clock (not `Utc::now`) so tests can control it.
    let oldest = sqlx::query_scalar::<_, String>(
        "SELECT f.at FROM flips f \
         WHERE f.id = (SELECT MIN(flip_id) FROM outbox WHERE state = 'pending')",
    )
    .fetch_optional(&state.pool);
    match tokio::time::timeout(Duration::from_secs(1), oldest).await {
        Ok(Ok(at)) => {
            // No pending row means age 0. A timestamp that fails to parse is an
            // error like any other: omit the line and count it.
            let age = match at.as_deref().map(crate::db::parse_ts).transpose() {
                Ok(Some(t)) => Some((state.clock.now() - t).num_milliseconds().max(0) as f64 / 1e3),
                Ok(None) => Some(0.0),
                Err(_) => None,
            };
            match age {
                Some(age) => {
                    gauge_header(
                        &mut out,
                        "ferroping_outbox_oldest_pending_age_seconds",
                        "Age of the oldest notification still waiting, counted from the flip time (includes retry backoff; 0 if none).",
                    );
                    let _ = writeln!(out, "ferroping_outbox_oldest_pending_age_seconds {age:.3}");
                }
                None => scrape_error(m),
            }
        }
        _ => scrape_error(m),
    }
    gauge_header(
        &mut out,
        "ferroping_scheduled_checks",
        "Checks with a pending deadline.",
    );
    let _ = writeln!(
        out,
        "ferroping_scheduled_checks {}",
        state.scheduler.queue_len()
    );
    gauge_header(
        &mut out,
        "ferroping_flip_commit_delay_max_seconds",
        "Longest time from a status change to its commit, since start.",
    );
    let _ = writeln!(
        out,
        "ferroping_flip_commit_delay_max_seconds {:.3}",
        load(&m.flip_commit_delay_max_ms) as f64 / 1e3
    );
    gauge_header(
        &mut out,
        "ferroping_writer_failing",
        "1 while the last write batch failed.",
    );
    let _ = writeln!(
        out,
        "ferroping_writer_failing {}",
        m.writer_failing.load(Ordering::Relaxed) as u8
    );
    gauge_header(
        &mut out,
        "ferroping_merge_failing",
        "1 while the last staged-ping merge failed.",
    );
    let _ = writeln!(
        out,
        "ferroping_merge_failing {}",
        m.merge_failing.load(Ordering::Relaxed) as u8
    );
    gauge_header(
        &mut out,
        "ferroping_writer_last_batch_timestamp_seconds",
        "Unix time of the last committed write batch (0 if none yet).",
    );
    let _ = writeln!(
        out,
        "ferroping_writer_last_batch_timestamp_seconds {}",
        m.writer_last_batch_secs.load(Ordering::Relaxed)
    );
    gauge_header(
        &mut out,
        "ferroping_build_info",
        "Build information; the value is always 1.",
    );
    let _ = writeln!(
        out,
        "ferroping_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );
    // File sizes come from metadata, so they cost no DB query. A missing WAL file
    // (no writes since a checkpoint) is a size of 0, not an error.
    let db_path = state.cfg.database_path();
    let mut wal_name = db_path.clone().into_os_string();
    wal_name.push("-wal");
    let wal_path = std::path::PathBuf::from(wal_name);
    match std::fs::metadata(&db_path) {
        Ok(md) => {
            gauge_header(
                &mut out,
                "ferroping_db_size_bytes",
                "Size of the database file.",
            );
            let _ = writeln!(out, "ferroping_db_size_bytes {}", md.len());
        }
        Err(_) => scrape_error(m),
    }
    let wal_len = match std::fs::metadata(&wal_path) {
        Ok(md) => Some(md.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    };
    match wal_len {
        Some(len) => {
            gauge_header(
                &mut out,
                "ferroping_db_wal_size_bytes",
                "Size of the WAL file.",
            );
            let _ = writeln!(out, "ferroping_db_wal_size_bytes {len}");
        }
        None => scrape_error(m),
    }
    // Linux only: every open file or socket is one entry in /proc/self/fd (the
    // directory listing itself holds one more, which we subtract).
    if cfg!(target_os = "linux")
        && let Ok(rd) = std::fs::read_dir("/proc/self/fd")
    {
        gauge_header(
            &mut out,
            "ferroping_process_open_fds",
            "Open file descriptors.",
        );
        let _ = writeln!(
            out,
            "ferroping_process_open_fds {}",
            rd.count().saturating_sub(1)
        );
    }
    // Last, so this scrape's own failures are already counted.
    counter(
        &mut out,
        "ferroping_metrics_scrape_errors_total",
        "Scrape-time queries that failed; their series were left out.",
        load(&m.scrape_errors_total),
    );
    out
}

/// Note that a series was left out of this scrape because its query failed.
fn scrape_error(m: &crate::common::metrics::Metrics) {
    m.scrape_errors_total.fetch_add(1, Ordering::Relaxed);
}
