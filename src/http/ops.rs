//! Operational endpoints: `/livez` (is the process up), `/readyz` (can it take
//! traffic; `/healthz` is an alias) and `/metrics` for Prometheus.
//!
//! Use `/livez` to decide on restarts and `/readyz` for load balancers. Do not
//! restart on a failing `/readyz` caused by a full disk: the pings queued in memory
//! would be lost. Bodies are fixed short strings and reveal nothing sensitive.

use std::fmt::Write;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::app::AppState;
use crate::http::rate_limit::secrets_match;
use crate::metrics::KIND_LABELS;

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
    counter(
        &mut out,
        "ferroping_schedule_errors_total",
        "Cron schedules that could not be evaluated (the check falls back to last ping + grace).",
        crate::metrics::SCHEDULE_ERRORS_TOTAL.load(std::sync::atomic::Ordering::Relaxed),
    );
    counter(
        &mut out,
        "ferroping_merge_errors_total",
        "Failed merges of staged pings into the main ping table.",
        load(&m.merge_errors_total),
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
    let pending = crate::db::outbox::pending_count(&state.pool)
        .await
        .unwrap_or(-1);
    gauge_header(
        &mut out,
        "ferroping_outbox_pending",
        "Notifications waiting to be sent.",
    );
    let _ = writeln!(out, "ferroping_outbox_pending {pending}");
    // Rows waiting in `pings_new`: grows if merges keep failing. Omitted (never -1)
    // when the count errors or takes over a second, so a busy DB cannot stall a scrape.
    let staged =
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM pings_new").fetch_one(&state.pool);
    if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(1), staged).await {
        gauge_header(
            &mut out,
            "ferroping_pings_staged",
            "Pings waiting in the staging table to be merged.",
        );
        let _ = writeln!(out, "ferroping_pings_staged {n}");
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
    out
}
