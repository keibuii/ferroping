//! HTTP layer: routes and handlers.
//!
//! `router` merges one `Router` per area: `ping` (the hot path), `api` (REST,
//! under `/api/v1`), `dashboard` (HTML) and `ops` (`/livez`, `/readyz`,
//! `/healthz`, `/metrics`). The outermost layer adds the security headers to
//! every response, including 404s and errors. The shared helpers are
//! `client_ip` (trusted-proxy handling), `rate_limit` and `error`.
//!
//! Rust concepts shown here:
//! - Modules as folders: `pub mod` lines declare the children, and each child is
//!   a file or a directory with its own `mod.rs`.
//! - Composing a `Router` from parts with `merge`, and a shared `State` set once
//!   with `with_state`.
//! - Middleware as a function (`map_response`) layered over the whole router.
//! - Polling a future by hand once (`std::future::poll_fn`) before deciding to
//!   wrap it in a timer: `read_body` only arms a timeout when the body is not
//!   already complete.

pub mod api;
pub mod client_ip;
pub mod dashboard;
pub mod error;
pub mod ops;
pub mod ops_client;
pub mod ping;
pub mod rate_limit;
pub mod server;

use std::future::Future;
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::app::AppState;

/// How long a client may take to send a request body once its headers are in.
/// The same budget as for the headers: hyper's header timeout ends when the
/// headers arrive, so without this a client could send headers, then trickle
/// (or never send) the body and hold a connection slot forever.
pub(crate) const BODY_READ_TIMEOUT: Duration = crate::http::server::HEADER_READ_TIMEOUT;

/// Read a request body of at most `limit` bytes within [`BODY_READ_TIMEOUT`].
///
/// Used for the bodies read before any authentication: the ping body and the
/// `/login` form. Errors are ready-made responses: `413` when too large (or
/// unreadable), `408` with `Connection: close` when too slow.
///
/// The read is polled once first. A body that is empty or already complete
/// (most pings) finishes there, so the hot path arms no timer for it.
pub(crate) async fn read_body(body: Body, limit: usize) -> Result<Bytes, Response> {
    let mut read = std::pin::pin!(axum::body::to_bytes(body, limit));
    let first = std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
    let result = match first {
        Poll::Ready(r) => r,
        Poll::Pending => match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
            Ok(r) => r,
            Err(_) => {
                return Err((
                    StatusCode::REQUEST_TIMEOUT,
                    // The rest of the body may still arrive; do not try to
                    // read it as the next request.
                    [(header::CONNECTION, "close")],
                    "request body timeout",
                )
                    .into_response());
            }
        },
    };
    result.map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "payload too large").into_response())
}

/// All routes of the application.
pub fn router(state: AppState) -> Router {
    Router::new()
        .merge(ping::routes())
        .merge(api::routes(state.clone()))
        .merge(dashboard::routes(state.clone()))
        .merge(ops::routes(state.cfg.metrics_enabled))
        .with_state(state)
        // Outermost layer: every response (also 404s and errors) gets the headers.
        .layer(axum::middleware::map_response(security_headers))
}

/// The Content-Security-Policy: scripts, styles and images only from our own origin
/// (plus `data:` images), no framing, no `<base>`, forms post only to us. The
/// dashboard has no inline scripts or styles, so nothing needs `'unsafe-inline'`.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
                   img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; \
                   form-action 'self'";

async fn security_headers<B>(mut res: axum::http::Response<B>) -> axum::http::Response<B> {
    use axum::http::{HeaderValue, header};
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    res
}
