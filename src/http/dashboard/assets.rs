//! Serves the dashboard's static files (HTMX, CSS, `app.js`, `theme.js`, the icons).
//!
//! The icons are the mark of `favicon.svg` in three forms:
//! - `favicon.svg` for current browsers;
//! - `favicon.ico` (16, 32 and 48 px PNGs) for browsers without SVG favicons,
//!   which also ask for `/favicon.ico` on their own;
//! - `apple-touch-icon.png` (180 px, opaque, square: iOS rounds the corners)
//!   for "Add to Home Screen" and Safari bookmarks.
//!
//! The PNGs are rendered from the SVG; re-render them when it changes.
//!
//! Browsers may keep these files for a day. Pages link the CSS and the scripts through
//! [`versioned`], whose URL changes with the content, so an upgrade takes effect at once.
//!
//! Rust concepts shown here:
//! - `include_bytes!`: the files are baked into the binary at compile time, so
//!   the single executable needs no `static/` directory at run time.
//! - `LazyLock`: a `static` computed once, on first use, and shared by all threads.
//! - A `match` on `&str` returning a tuple, so the 404 case is just another arm.

use std::sync::LazyLock;

use axum::extract::Path;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

const HTMX: &[u8] = include_bytes!("../../../static/htmx.min.js");
const CSS: &[u8] = include_bytes!("../../../static/app.css");
const APP_JS: &[u8] = include_bytes!("../../../static/app.js");
const THEME_JS: &[u8] = include_bytes!("../../../static/theme.js");
// The rust tile with a white mark reads on light and dark tab bars alike, so
// one file serves both themes.
const FAVICON: &[u8] = include_bytes!("../../../static/favicon.svg");
const FAVICON_ICO: &[u8] = include_bytes!("../../../static/favicon.ico");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../../../static/apple-touch-icon.png");

/// One hash over every file that pages link with a version. One for all of them is
/// enough: they only change together, with a new ferroping.
static VERSION: LazyLock<String> = LazyLock::new(|| {
    let mut hash = Sha256::new();
    for file in [HTMX, CSS, APP_JS, THEME_JS] {
        hash.update(file);
    }
    // 4 bytes (8 hex digits) are plenty to tell two releases apart.
    hash.finalize()[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
});

/// The URL of a static file for use in a page: `/static/app.css?v=1a2b3c4d`. Called from
/// `base.html`. The server ignores the query; it only makes browsers fetch a new version.
pub(in crate::http) fn versioned(file: &str) -> String {
    format!("/static/{file}?v={}", *VERSION)
}

pub(super) async fn static_file(Path(file): Path<String>) -> Response {
    serve(&file)
}

/// For the files browsers and iOS look for at the site root, outside `/static/`.
pub(super) async fn favicon_ico() -> Response {
    serve("favicon.ico")
}

pub(super) async fn apple_touch_icon() -> Response {
    serve("apple-touch-icon.png")
}

fn serve(file: &str) -> Response {
    let (body, mime) = match file {
        "htmx.min.js" => (HTMX, "text/javascript; charset=utf-8"),
        "app.css" => (CSS, "text/css; charset=utf-8"),
        "app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "theme.js" => (THEME_JS, "text/javascript; charset=utf-8"),
        "favicon.svg" => (FAVICON, "image/svg+xml"),
        "favicon.ico" => (FAVICON_ICO, "image/x-icon"),
        "apple-touch-icon.png" => (APPLE_TOUCH_ICON, "image/png"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_dark_blocks_have_the_same_colours() {
        let css = std::str::from_utf8(CSS).unwrap();
        let block = |selector: &str| {
            let (_, rest) = css.split_once(selector).expect(selector);
            rest.split_once('}').unwrap().0.trim()
        };
        let system = block(":root:not([data-theme=light]) {");
        assert!(system.contains("--bg:"));
        assert_eq!(system, block(":root[data-theme=dark] {"));
    }
}
