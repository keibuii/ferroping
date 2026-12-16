//! The web dashboard: server-rendered HTML (askama templates) plus a little
//! HTMX for auto-refreshing the check list. No JavaScript build step.
//!
//! Rust concepts shown here:
//! - `#[derive(Template)]`: askama compiles each template into Rust code at build
//!   time, so a typo in a variable name is a compile error, and values are
//!   HTML-escaped automatically.
//! - Small "view model" structs (in `views.rs`) that hold display-ready strings,
//!   keeping logic out of templates.
//! - Splitting one big module into a directory of sub-modules: `mod` declares
//!   them, `pub(super)` shares items with this parent only.
//!
//! One file per page group: `login`, `list` (check list), `checks` (detail),
//! `check_form`, `channels`, `views` (formatting + row structs), `assets`;
//! `auth` is the session/cookie/same-origin machinery.

pub(in crate::http) mod assets;
pub mod auth;
mod channels;
mod check_form;
mod checks;
mod list;
mod login;
mod views;

use askama::Template;
use axum::Router;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use uuid::Uuid;

use crate::app::AppState;

pub fn routes(state: AppState) -> Router<AppState> {
    // Every state-changing route (POST) goes through the same-origin check; the
    // login form too, since login CSRF is a real attack.
    let posts = Router::new()
        .route("/login", post(login::login))
        .route("/logout", post(login::logout))
        .route("/checks", post(check_form::create_check_form))
        .route("/checks/{id}", post(check_form::update_check_form))
        .route("/checks/{id}/pause", post(checks::pause_form))
        .route("/checks/{id}/delete", post(checks::delete_form))
        .route("/channels", post(channels::create_channel_form))
        .route("/channels/{id}", post(channels::update_channel_form))
        .route("/channels/{id}/delete", post(channels::delete_channel_form))
        .route("/channels/{id}/test", post(channels::test_channel_form))
        .layer(axum::middleware::from_fn_with_state(
            state,
            auth::require_same_origin,
        ));
    Router::new()
        .merge(posts)
        .route("/login", get(login::login_page))
        .route("/", get(list::index))
        .route("/partials/checks", get(list::checks_partial))
        .route("/checks/new", get(check_form::new_check_page))
        .route("/checks/{id}", get(checks::check_page))
        .route("/checks/{id}/edit", get(check_form::edit_check_page))
        .route("/channels", get(channels::channels_page))
        .route("/channels/new", get(channels::new_channel_page))
        .route("/channels/{id}/edit", get(channels::edit_channel_page))
        .route("/static/{file}", get(assets::static_file))
        .route("/favicon.ico", get(assets::favicon_ico))
        .route("/apple-touch-icon.png", get(assets::apple_touch_icon))
}

pub(super) fn render<T: Template>(t: &T) -> Response {
    match t.render() {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "template error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub(super) fn render_status<T: Template>(status: StatusCode, t: &T) -> Response {
    let mut r = render(t);
    *r.status_mut() = status;
    r
}

/// Plain-text 404, for the static-file route only: every dashboard page
/// answers an unknown id with the HTML error page (`ServiceError::NotFound`).
pub(super) fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

pub(super) fn parse_id(s: &str) -> Option<Uuid> {
    s.parse().ok()
}
