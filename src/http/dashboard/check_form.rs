//! The new/edit check form: the `CheckForm` the browser submits, its parsing
//! into service inputs, and the four handlers (new, create, edit, update).
//!
//! Rust concepts shown here:
//! - `TryFrom<&CheckForm> for NewCheck`: turning a browser form (all strings)
//!   into a typed service input can fail, and `try_from` says so in its type.
//! - `#[serde(default)]`: a missing form field becomes an empty string instead
//!   of a rejected request.
//! - Re-rendering a form with the user's input after a validation error.

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::auth::Session;
use super::views::ChannelOption;
use super::{parse_id, render_status};
use crate::app::AppState;
use crate::db;
use crate::domain::model::{Check, Schedule};
use crate::http::error::DashboardError;
use crate::service::ServiceError;
use crate::service::checks::{
    CheckChanges, DEFAULT_GRACE_SECS, DEFAULT_PERIOD_SECS, NewCheck, ScheduleInput, create_check,
    update_check,
};

#[derive(Template)]
#[template(path = "check_form.html")]
struct CheckFormPage {
    mode: FormMode,
    form: CheckForm,
    channels: Vec<ChannelOption>,
    error: Option<String>,
}

/// Which form this is, set by the handler (not guessed from the action URL).
#[derive(Clone, Copy)]
enum FormMode {
    New,
    Edit(Uuid),
}

impl FormMode {
    fn title(self) -> &'static str {
        match self {
            FormMode::New => "New check",
            FormMode::Edit(_) => "Edit check",
        }
    }

    /// New posts to the collection; edit posts to one check.
    fn action(self) -> String {
        match self {
            FormMode::New => "/checks".into(),
            FormMode::Edit(id) => format!("/checks/{id}"),
        }
    }

    fn is_new(self) -> bool {
        matches!(self, FormMode::New)
    }
}

/// The check form, as submitted by the browser.
#[derive(Debug, Clone, Deserialize)]
pub struct CheckForm {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: String,
    pub schedule_kind: String,
    #[serde(default)]
    pub period_secs: String,
    #[serde(default)]
    pub cron: String,
    #[serde(default)]
    pub tz: String,
    #[serde(default)]
    pub grace_secs: String,
    #[serde(default)]
    pub channels: Vec<String>,
    /// Optional, creation only: keep an existing ping URL's key.
    #[serde(default)]
    pub ping_key: String,
}

impl CheckForm {
    fn blank() -> CheckForm {
        CheckForm {
            name: String::new(),
            description: String::new(),
            tags: String::new(),
            schedule_kind: "period".into(),
            period_secs: DEFAULT_PERIOD_SECS.to_string(),
            cron: "0 * * * *".into(),
            tz: "UTC".into(),
            grace_secs: DEFAULT_GRACE_SECS.to_string(),
            channels: Vec::new(),
            ping_key: String::new(),
        }
    }

    fn from_check(c: &Check) -> CheckForm {
        let mut f = CheckForm::blank();
        f.name = c.name.clone();
        f.description = c.description.clone();
        f.tags = c.tags.join(" ");
        f.grace_secs = c.grace.num_seconds().to_string();
        match &c.schedule {
            Schedule::Period { period } => {
                f.schedule_kind = "period".into();
                f.period_secs = period.num_seconds().to_string();
            }
            Schedule::Cron { expr, tz, .. } => {
                f.schedule_kind = "cron".into();
                f.cron = expr.clone();
                f.tz = tz.name().to_string();
            }
        }
        f.channels = c.channel_ids.iter().map(Uuid::to_string).collect();
        f
    }

    fn number(field: &str, v: &str) -> Result<i64, ServiceError> {
        v.trim().parse().map_err(|_| {
            ServiceError::Invalid(format!("{field} must be a whole number of seconds"))
        })
    }

    fn schedule(&self) -> Result<ScheduleInput, ServiceError> {
        Ok(match self.schedule_kind.as_str() {
            "cron" => ScheduleInput::Cron {
                cron: self.cron.trim().to_string(),
                tz: self.tz.trim().to_string(),
            },
            _ => ScheduleInput::Period {
                period_secs: Self::number("period", &self.period_secs)?,
            },
        })
    }

    fn channel_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        self.channels
            .iter()
            .map(|s| {
                s.parse()
                    .map_err(|_| ServiceError::Invalid("bad channel id".into()))
            })
            .collect()
    }
}

/// Parse the form's strings into a service input. Only the shape is checked
/// here (numbers, UUIDs); the service validates the values.
impl TryFrom<&CheckForm> for NewCheck {
    type Error = ServiceError;

    fn try_from(f: &CheckForm) -> Result<Self, Self::Error> {
        let ping_key = match f.ping_key.trim() {
            "" => None,
            k => Some(
                k.parse()
                    .map_err(|_| ServiceError::Invalid("ping key must be a UUID".into()))?,
            ),
        };
        Ok(NewCheck {
            ping_key,
            name: f.name.clone(),
            description: Some(f.description.clone()),
            tags: Some(vec![f.tags.clone()]),
            schedule: Some(f.schedule()?),
            grace_secs: Some(CheckForm::number("grace", &f.grace_secs)?),
            channels: Some(f.channel_ids()?),
        })
    }
}

/// The edit form sends every field, so every field is changed.
impl TryFrom<&CheckForm> for CheckChanges {
    type Error = ServiceError;

    fn try_from(f: &CheckForm) -> Result<Self, Self::Error> {
        let c = NewCheck::try_from(f)?;
        Ok(CheckChanges {
            name: Some(c.name),
            description: c.description,
            tags: c.tags,
            schedule: c.schedule,
            grace_secs: c.grace_secs,
            channels: c.channels,
        })
    }
}

async fn channel_options(
    state: &AppState,
    selected: &[String],
) -> Result<Vec<ChannelOption>, DashboardError> {
    Ok(db::channels::list(&state.pool)
        .await?
        .into_iter()
        .map(|c| ChannelOption {
            selected: selected.contains(&c.id.to_string()),
            id: c.id.to_string(),
            label: format!("{} ({})", c.name, c.kind),
        })
        .collect())
}

async fn form_page(
    state: &AppState,
    mode: FormMode,
    form: CheckForm,
    error: Option<String>,
) -> Result<Response, DashboardError> {
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let channels = channel_options(state, &form.channels).await?;
    Ok(render_status(
        status,
        &CheckFormPage {
            mode,
            form,
            channels,
            error,
        },
    ))
}

pub(super) async fn new_check_page(
    _s: Session,
    State(state): State<AppState>,
) -> Result<Response, DashboardError> {
    form_page(&state, FormMode::New, CheckForm::blank(), None).await
}

pub(super) async fn create_check_form(
    _s: Session,
    State(state): State<AppState>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<CheckForm>,
) -> Result<Response, DashboardError> {
    let result = match NewCheck::try_from(&form) {
        Ok(input) => create_check(&state, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(c) => Ok(Redirect::to(&format!("/checks/{}", c.id)).into_response()),
        Err(ServiceError::Invalid(msg)) | Err(ServiceError::Conflict(msg)) => {
            form_page(&state, FormMode::New, form, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn edit_check_page(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let Some(check) = parse_id(&id).and_then(|id| state.registry.get(&id)) else {
        return Err(ServiceError::NotFound.into());
    };
    form_page(
        &state,
        FormMode::Edit(check.id),
        CheckForm::from_check(&check),
        None,
    )
    .await
}

pub(super) async fn update_check_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum_extra::extract::Form(form): axum_extra::extract::Form<CheckForm>,
) -> Result<Response, DashboardError> {
    let Some(id) = parse_id(&id) else {
        return Err(ServiceError::NotFound.into());
    };
    let result = match CheckChanges::try_from(&form) {
        Ok(input) => update_check(&state, id, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(_) => Ok(Redirect::to(&format!("/checks/{id}")).into_response()),
        Err(ServiceError::Invalid(msg)) => {
            form_page(&state, FormMode::Edit(id), form, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}
