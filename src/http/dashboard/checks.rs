//! The check detail page and the pause/delete buttons.
//!
//! Rust concepts shown here:
//! - `let ... else`: bail out early when a lookup fails, keeping the happy path
//!   unindented.
//! - `Result<Response, DashboardError>` with `?`: a `ServiceError` or `DbError`
//!   becomes the dashboard's HTML error page without any `map_err`.
//! - Iterator chains (`into_iter().map(..).collect()`) turning DB rows into
//!   display-ready view models.

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};

use super::auth::Session;
use super::views::{CheckRow, FlipRow, PingRow, ago, human};
use super::{parse_id, render};
use crate::app::AppState;
use crate::db;
use crate::http::error::DashboardError;
use crate::service::ServiceError;
use crate::service::checks::{delete_check, pause_check};

#[derive(Template)]
#[template(path = "check_detail.html")]
struct CheckPage {
    row: CheckRow,
    description: String,
    ping_url: String,
    grace: String,
    last_duration: String,
    n_pings: i64,
    channels: Vec<String>,
    pings: Vec<PingRow>,
    flips: Vec<FlipRow>,
    /// The time zone the times above are shown in (`notify_timezone`), so the
    /// page and the alerts agree.
    tz: String,
}

pub(super) async fn check_page(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let Some(check) = parse_id(&id).and_then(|id| state.registry.get(&id)) else {
        return Err(ServiceError::NotFound.into());
    };
    let now = state.clock.now();
    let tz = state.cfg.notify_tz();
    let all_channels = db::channels::list(&state.pool).await?;
    let pings = db::pings::list_for_check(&state.pool, check.id, 50)
        .await?
        .into_iter()
        .map(|p| PingRow {
            kind: match p.kind.exit_code() {
                Some(c) => format!("exit {c}"),
                None => p.kind.as_str().to_string(),
            },
            at: p
                .at
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            ago: ago(now, Some(p.at)),
            remote_addr: p.remote_addr.unwrap_or_default(),
            duration: p.duration_ms.map(|d| format!("{d} ms")).unwrap_or_default(),
            body: p.body,
        })
        .collect();
    let flips = db::pings::list_flips(&state.pool, check.id, 20)
        .await?
        .into_iter()
        .map(|f| FlipRow {
            from: f.from.as_str(),
            to: f.to.as_str(),
            at: f
                .at
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            reason: f.reason,
        })
        .collect();
    Ok(render(&CheckPage {
        row: CheckRow::new(&check, now),
        description: check.description.clone(),
        // The owner needs the secret key to set up the job; this page is
        // behind the login.
        ping_url: format!("{}/ping/{}", state.cfg.base(), check.ping_key),
        grace: human(check.grace.num_seconds()),
        last_duration: check
            .last_duration_ms
            .map(|d| format!("{d} ms"))
            .unwrap_or_else(|| "—".into()),
        n_pings: check.n_pings,
        channels: all_channels
            .iter()
            .filter(|c| check.channel_ids.contains(&c.id))
            .map(|c| format!("{} ({})", c.name, c.kind))
            .collect(),
        pings,
        flips,
        tz: tz.name().to_string(),
    }))
}

pub(super) async fn pause_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    pause_check(&state, id).await?;
    Ok(Redirect::to(&format!("/checks/{id}")).into_response())
}

pub(super) async fn delete_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    delete_check(&state, id).await?;
    Ok(Redirect::to("/").into_response())
}

// ---------- channels ----------
