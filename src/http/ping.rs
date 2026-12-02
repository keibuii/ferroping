//! The ping endpoint — the hot path.
//!
//! A request here must never wait for the database. The URL carries the
//! check's secret ping key, not its public id. The handler:
//! 0. finds the check's id from the key (in memory; an unknown key is a 404),
//! 1. reserves a slot in the writer queue and charges the body bytes against
//!    the queue's byte budget (or answers `503` if either is full),
//! 2. updates the check in the in-memory registry,
//! 3. hands the write event to the reserved slot and answers `OK`.
//!
//! Reserving *before* touching the registry guarantees that a rejected ping
//! leaves no trace, and an accepted one can always be queued.
//!
//! Rust concepts shown here: axum extractors (`State`, `Path`, `RawQuery`), building
//! responses from tuples, and `mpsc::Sender::try_reserve` ("permit") for
//! backpressure without blocking.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;

use axum::Router;
use axum::extract::{ConnectInfo, Path, RawQuery, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodFilter;
use axum::routing::on;
use chrono::{DateTime, Utc};
use tokio::sync::mpsc::error::TrySendError;

use crate::app::AppState;
use crate::http::client_ip::client_ip;
use crate::metrics::{add, kind_index};
use crate::model::{PingKey, PingKind, mask_id};
use crate::state::PingInput;
use crate::writer::WriteEvent;

/// Requests larger than this are rejected outright (stored bodies are truncated
/// much earlier, to `ping_body_limit`).
pub const MAX_REQUEST_BODY: usize = 1 << 20;

pub fn routes() -> Router<AppState> {
    let methods = MethodFilter::GET
        .or(MethodFilter::HEAD)
        .or(MethodFilter::POST);
    Router::new()
        .route("/ping/{key}", on(methods, ping_success))
        .route("/ping/{key}/{action}", on(methods, ping_action))
}

/// Longest `rid` we keep, in characters.
const RID_MAX_CHARS: usize = 100;

/// First `rid` value of a raw query string, cut to [`RID_MAX_CHARS`] characters.
///
/// Healthchecks accepts `?rid=a&rid=b` (it takes the first), but a serde
/// `Query<struct>` extractor rejects the repeat with a 400. So we read the raw
/// query and scan it ourselves. Other parameters are ignored. On the common
/// no-query path this does nothing and allocates nothing; parsing is lazy and
/// stops at the first `rid`. Truncating by `chars()` never splits a multibyte
/// character.
fn first_rid(raw_query: Option<&str>) -> Option<String> {
    let raw = raw_query.filter(|q| !q.is_empty())?;
    form_urlencoded::parse(raw.as_bytes())
        .find(|(k, _)| k == "rid")
        .map(|(_, v)| v.chars().take(RID_MAX_CHARS).collect())
}

async fn ping_success(
    State(state): State<AppState>,
    Path(key): Path<String>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    handle(
        state,
        &key,
        PingKind::Success,
        first_rid(query.as_deref()),
        req,
    )
    .await
}

async fn ping_action(
    State(state): State<AppState>,
    Path((key, action)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    req: Request,
) -> Response {
    let kind = match action.as_str() {
        "start" => PingKind::Start,
        "fail" => PingKind::Fail,
        "log" => PingKind::Log,
        code => match code.parse::<u8>() {
            Ok(c) => PingKind::ExitCode(c),
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid url format").into_response(),
        },
    };
    handle(state, &key, kind, first_rid(query.as_deref()), req).await
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Keep at most `limit` bytes, cutting on a UTF-8 character boundary.
pub fn truncate_body(bytes: &[u8], limit: usize) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(limit.saturating_add(4))]);
    if text.len() <= limit {
        return text.into_owned();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn header_string(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(200).collect())
}

async fn handle(
    state: AppState,
    key: &str,
    kind: PingKind,
    rid: Option<String>,
    req: Request,
) -> Response {
    let Ok(key) = key.parse::<PingKey>() else {
        add(&state.metrics.pings_unknown_total, 1);
        return not_found();
    };
    // Cheap existence check first, so unknown keys never cost a queue slot.
    // From here on the check is addressed by its public id, like everywhere else.
    let Some(id) = state.registry.id_for_ping_key(&key) else {
        add(&state.metrics.pings_unknown_total, 1);
        return not_found();
    };

    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_REQUEST_BODY).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response(),
    };
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);

    // 1. Backpressure: get a guaranteed slot in the writer queue, or give up.
    let permit = match state.writer_tx.try_reserve() {
        Ok(p) => p,
        Err(TrySendError::Full(())) => {
            add(&state.metrics.pings_rejected_total, 1);
            // This client's ping is lost to us, so its check may look overdue
            // later through no fault of its own: hold DOWN flips for a while.
            // One relaxed atomic `fetch_max`, cheap even on a 503 storm.
            state.metrics.note_impaired(state.clock.now());
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::RETRY_AFTER, "1")],
                "busy, retry later",
            )
                .into_response();
        }
        Err(TrySendError::Closed(())) => {
            return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
        }
    };

    // 1b. Byte budget: the slot count alone would let 100 000 big bodies fill
    //     memory. One atomic add on the accepted path; a refusal rolls it back.
    //     Charging before any state change means a refused ping leaves no trace
    //     (dropping the permit frees its slot).
    let body = truncate_body(&bytes, state.cfg.ping_body_limit);
    let body_len = body.len();
    let prev = state
        .metrics
        .queued_bytes
        .fetch_add(body_len, Ordering::Relaxed);
    if prev.saturating_add(body_len) > state.cfg.writer_queue_bytes {
        state.metrics.release_queued_bytes(body_len);
        drop(permit);
        add(&state.metrics.pings_rejected_total, 1);
        state.metrics.note_impaired(state.clock.now());
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            "busy, retry later",
        )
            .into_response();
    }

    let input = PingInput {
        kind,
        rid,
        // Placeholder: `apply_ping_then` overwrites it with the time read
        // under the check's lock.
        at: DateTime::<Utc>::UNIX_EPOCH,
        method: parts.method.to_string(),
        remote_addr: client_ip(peer, &parts.headers, &state.cfg.trusted_proxies),
        user_agent: header_string(&parts.headers, header::USER_AGENT),
        body,
    };

    // 2. Update in-memory state (the check may have been deleted meanwhile),
    //    and queue the write while the check is still locked, so that events
    //    of one check reach the writer in the order they happened. The send
    //    never blocks: the slot was reserved above.
    let Some((flip, reschedule)) = state.registry.apply_ping_then(
        &id,
        input,
        || state.clock.now(),
        |outcome| {
            let summary = (outcome.flip.clone(), outcome.reschedule);
            permit.send(WriteEvent::Ping {
                record: outcome.record,
                snapshot: outcome.snapshot,
                flip: outcome.flip,
            });
            summary
        },
    ) else {
        // The check vanished: nothing was queued, so return the bytes.
        state.metrics.release_queued_bytes(body_len);
        add(&state.metrics.pings_unknown_total, 1);
        return not_found();
    };
    add(&state.metrics.pings_by_kind[kind_index(kind)], 1);
    if let Some(flip) = &flip {
        tracing::info!(check = %id, ping_key = %mask_id(&key), from = %flip.from, to = %flip.to, reason = %flip.reason, "status changed");
    }
    if let Some(at) = reschedule {
        state.scheduler.schedule(id, at);
    }
    (StatusCode::OK, "OK").into_response()
}

#[cfg(test)]
mod tests {
    use super::{first_rid, truncate_body};

    #[test]
    fn first_rid_cases() {
        assert_eq!(first_rid(None), None);
        assert_eq!(first_rid(Some("")), None);
        assert_eq!(first_rid(Some("other=1")), None);
        assert_eq!(first_rid(Some("rid=")), Some(String::new()));
        assert_eq!(first_rid(Some("rid=a&rid=b")), Some("a".into()));
        assert_eq!(first_rid(Some("x=1&rid=a&y=2")), Some("a".into()));
        assert_eq!(first_rid(Some("rid=a%20b%2Fc+d")), Some("a b/c d".into()));
        let long = format!("rid={}", "z".repeat(150));
        assert_eq!(first_rid(Some(&long)).unwrap().chars().count(), 100);
        // 150 two-byte characters: cut at 100 characters, not 100 bytes.
        let multi = format!("rid={}", "é".repeat(150));
        let got = first_rid(Some(&multi)).unwrap();
        assert_eq!(got.chars().count(), 100);
        assert_eq!(got.len(), 200);
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate_body("héllo".as_bytes(), 2), "h");
        assert_eq!(truncate_body(b"hello", 10), "hello");
        assert_eq!(truncate_body(b"hello", 0), "");
    }
}
