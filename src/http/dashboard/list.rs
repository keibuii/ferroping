//! The check list: query parameters, paging, the Down block and `ListView`.
//!
//! Rust concepts shown here:
//! - `Option<String>` query fields normalised once (`""` means "not set"), so
//!   the rest of the code never has to tell an empty filter from a missing one.
//! - Closures that capture nothing (`cursor_qs`) used as small local helpers.
//! - `?` with `map_err` to turn a parse error into the service's error type.

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use std::sync::atomic::Ordering;

use super::auth::Session;
use super::render;
use super::views::CheckRow;
use crate::app::AppState;
use crate::domain::model::Status;
use crate::domain::state::ListFilter;
use crate::http::error::DashboardError;
use crate::service::ServiceError;
use crate::service::checks::list_page;
use askama::Template;

/// A query string that does not parse (say `?q=a&q=b`) shows the dashboard's
/// error page instead of axum's plain-text 400.
fn query_params(
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<ListParams, DashboardError> {
    params
        .map(|Query(p)| p)
        .map_err(|e| ServiceError::Invalid(e.body_text()).into())
}

/// Rows per page of the check list.
const DASHBOARD_PAGE: usize = 100;

/// The list's query string: `q` (search), `status` and `after` (cursor).
/// An HTML form sends empty fields as `q=`; those count as "not set".
#[derive(Deserialize, Default)]
pub(super) struct ListParams {
    q: Option<String>,
    status: Option<String>,
    after: Option<String>,
}

impl ListParams {
    fn normalised(self) -> ListParams {
        let set = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
        ListParams {
            q: set(self.q).map(|s| s.trim().to_string()),
            status: set(self.status),
            after: set(self.after),
        }
    }

    /// `q` and `status` as a query string, without the cursor.
    fn filter_query(&self) -> String {
        let mut qs = form_urlencoded::Serializer::new(String::new());
        if let Some(q) = &self.q {
            qs.append_pair("q", q);
        }
        if let Some(s) = &self.status {
            qs.append_pair("status", s);
        }
        qs.finish()
    }
}

/// `path` with `query` appended, or bare `path` when the query is empty.
fn with_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// `a&b`, skipping empty parts.
fn join_query(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}&{b}"),
    }
}

/// One page of the check list, ready for `checks_table.html`.
pub struct ListView {
    pub rows: Vec<CheckRow>,
    /// A search or status filter is active (changes the empty-list message).
    pub filtered: bool,
    /// Link to the next page, if there is one.
    pub next_url: Option<String>,
    /// Link back to the first page, when not on it. A cursor only points
    /// forward, so "first page" replaces a "previous" link.
    pub first_url: Option<String>,
    /// Down checks matching `q`, shown above the table on the first page
    /// (no cursor, no status filter). The table is in name order, so on a
    /// large install a Down check could otherwise be many pages deep.
    pub down: Vec<CheckRow>,
    /// When `down` is truncated: how many there are, and the link to see all.
    pub down_more: Option<(usize, String)>,
    /// What the 5 s HTMX refresh requests: the same page and filter.
    pub partial_url: String,
    pub q: String,
    pub status: String,
}

fn list_view(state: &AppState, params: ListParams) -> Result<ListView, ServiceError> {
    let p = params.normalised();
    let status = p
        .status
        .as_deref()
        .map(str::parse::<Status>)
        .transpose()
        .map_err(|e| ServiceError::Invalid(format!("status: {e}")))?;
    let filter = ListFilter {
        status,
        tag: None,
        q: p.q.clone(),
    };
    let (checks, next) = list_page(state, &filter, p.after.as_deref(), DASHBOARD_PAGE)?;
    let now = state.clock.now();
    let (mut down, mut down_more) = (Vec::new(), None);
    if p.after.is_none() && p.status.is_none() {
        let down_filter = ListFilter {
            status: Some(Status::Down),
            ..filter.clone()
        };
        let (checks, more) = list_page(state, &down_filter, None, DASHBOARD_PAGE)?;
        down = checks.iter().map(|c| CheckRow::new(c, now)).collect();
        if more.is_some() {
            let all_down = ListParams {
                q: p.q.clone(),
                status: Some(Status::Down.as_str().to_string()),
                after: None,
            };
            down_more = Some((
                state.registry.count(&down_filter),
                with_query("/", &all_down.filter_query()),
            ));
        }
    }
    let filter_qs = p.filter_query();
    let cursor_qs = |c: &str| {
        form_urlencoded::Serializer::new(String::new())
            .append_pair("after", c)
            .finish()
    };
    let here = join_query(
        &filter_qs,
        &p.after.as_deref().map(cursor_qs).unwrap_or_default(),
    );
    Ok(ListView {
        rows: checks.iter().map(|c| CheckRow::new(c, now)).collect(),
        filtered: p.q.is_some() || p.status.is_some(),
        next_url: next.map(|c| with_query("/", &join_query(&filter_qs, &cursor_qs(&c)))),
        first_url: p.after.is_some().then(|| with_query("/", &filter_qs)),
        down,
        down_more,
        partial_url: with_query("/partials/checks", &here),
        q: p.q.unwrap_or_default(),
        status: p.status.unwrap_or_default(),
    })
}

#[derive(Template)]
#[template(path = "checks.html")]
struct ChecksPage {
    list: ListView,
    counts: Vec<(&'static str, usize)>,
    /// `status_counts.html` is shared with the partial; here it stays in place.
    oob: bool,
    /// `(value, selected)` for the status filter's options.
    statuses: Vec<(&'static str, bool)>,
    /// Check rows skipped at startup (the `ferroping_checks_unreadable`
    /// metric). It is fixed for the process's life, so the banner lives in the
    /// full page and not in the table fragment that HTMX refreshes.
    unreadable: u64,
}

#[derive(Template)]
#[template(path = "checks_partial.html")]
struct ChecksPartial {
    list: ListView,
    counts: Vec<(&'static str, usize)>,
    /// The badges are outside the swapped element, so the partial sends them
    /// as an out-of-band swap that HTMX applies by their `id`.
    oob: bool,
}

fn status_counts(state: &AppState) -> Vec<(&'static str, usize)> {
    state
        .registry
        .count_by_status()
        .iter()
        .map(|(s, n)| (s.as_str(), *n))
        .collect()
}

pub(super) async fn index(
    _s: Session,
    State(state): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<Response, DashboardError> {
    let list = list_view(&state, query_params(params)?)?;
    let counts = status_counts(&state);
    let statuses = Status::ALL
        .iter()
        .map(|s| (s.as_str(), s.as_str() == list.status))
        .collect();
    let unreadable = state.metrics.checks_unreadable.load(Ordering::Relaxed);
    Ok(render(&ChecksPage {
        list,
        counts,
        oob: false,
        statuses,
        unreadable,
    }))
}

pub(super) async fn checks_partial(
    _s: Session,
    State(state): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<Response, DashboardError> {
    let list = list_view(&state, query_params(params)?)?;
    Ok(render(&ChecksPartial {
        list,
        counts: status_counts(&state),
        oob: true,
    }))
}
