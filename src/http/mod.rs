//! HTTP layer: routes and handlers.

pub mod api;
pub mod client_ip;
pub mod dashboard;
pub mod error;
pub mod ops;
pub mod ping;
pub mod rate_limit;

use axum::Router;

use crate::app::AppState;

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
