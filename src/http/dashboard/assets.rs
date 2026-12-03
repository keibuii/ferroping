//! Serves the dashboard's static files (HTMX, CSS, `app.js`, the favicon).
//!
//! Rust concepts shown here:
//! - `include_bytes!`: the files are baked into the binary at compile time, so
//!   the single executable needs no `static/` directory at run time.
//! - A `match` on `&str` returning a tuple, so the 404 case is just another arm.

use axum::extract::Path;
use axum::http::header;
use axum::response::{IntoResponse, Response};

const HTMX: &[u8] = include_bytes!("../../../static/htmx.min.js");
const CSS: &[u8] = include_bytes!("../../../static/app.css");
const APP_JS: &[u8] = include_bytes!("../../../static/app.js");
// The rust tile with a white mark reads on light and dark tab bars alike, so
// one file serves both themes.
const FAVICON: &[u8] = include_bytes!("../../../static/favicon.svg");

pub(super) async fn static_file(Path(file): Path<String>) -> Response {
    let (body, mime) = match file.as_str() {
        "htmx.min.js" => (HTMX, "text/javascript; charset=utf-8"),
        "app.css" => (CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "favicon.svg" => (FAVICON, "image/svg+xml"),
        _ => return super::not_found(),
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        body,
    )
        .into_response()
}
