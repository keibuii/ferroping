//! The notification channel pages: list, add, edit, delete and send-a-test.
//!
//! A channel's secret (bot token, webhook URL) is never put back into a page.
//! The edit form leaves its field empty, with the hidden form as a hint, and
//! an empty field keeps the stored secret (`notify::secrets`).
//!
//! Rust concepts shown here:
//! - `impl TryFrom<&ChannelForm> for NewChannel`: one form for every channel
//!   kind, parsed into a typed service input that can fail.
//! - `#[derive(Default)]` plus struct update syntax (`..Default::default()`).
//! - `match` on a `Result` to turn some errors into a flash message and let
//!   the rest propagate.

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::auth::Session;
use super::views::ChannelItem;
use super::{parse_id, render, render_status};
use crate::app::AppState;
use crate::db;
use crate::db::channels::ChannelKind;
use crate::http::error::DashboardError;
use crate::notify::secrets::{redact_value, secret_field};
use crate::service::ServiceError;
use crate::service::channels::{
    ChannelChanges, NewChannel, create_channel, delete_channel, test_channel, update_channel,
};
use uuid::Uuid;

#[derive(Template)]
#[template(path = "channels.html")]
struct ChannelsPage {
    channels: Vec<ChannelItem>,
    flash: Option<String>,
}

/// `?test=ok|failed`, set by the redirect after a channel test. Only these
/// two values are known; anything else is ignored, so no query text is ever
/// reflected into the page.
#[derive(Debug, Deserialize, Default)]
pub(super) struct ChannelsQuery {
    test: Option<String>,
}

pub(super) async fn channels_page(
    _s: Session,
    State(state): State<AppState>,
    Query(q): Query<ChannelsQuery>,
) -> Result<Response, DashboardError> {
    let flash = match q.test.as_deref() {
        Some("ok") => Some("Test notification sent.".to_string()),
        Some("failed") => {
            Some("Test failed: the notification could not be delivered. See the server log.".into())
        }
        _ => None,
    };
    let channels = db::channels::list(&state.pool).await?;
    Ok(render(&ChannelsPage {
        channels: channels.iter().map(ChannelItem::from).collect(),
        flash,
    }))
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelForm {
    pub name: String,
    /// Absent on the edit form, whose kind comes from the stored channel.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub bot_token: String,
    #[serde(default)]
    pub chat_id: String,
    #[serde(default)]
    pub message_thread_id: String,
}

impl ChannelForm {
    /// The config for `kind` from this form's fields. A field left empty is
    /// sent empty: on create the notifier refuses it, on edit the service
    /// keeps the stored secret in its place.
    fn config(&self, kind: ChannelKind) -> Result<serde_json::Value, ServiceError> {
        Ok(match kind {
            ChannelKind::Webhook => serde_json::json!({ "url": self.url.trim() }),
            ChannelKind::Telegram => {
                let mut c = serde_json::json!({
                    "bot_token": self.bot_token.trim(),
                    "chat_id": self.chat_id.trim(),
                });
                let topic = self.message_thread_id.trim();
                if !topic.is_empty() {
                    let id: i64 = topic
                        .parse()
                        .map_err(|_| ServiceError::Invalid("topic id must be a number".into()))?;
                    c["message_thread_id"] = serde_json::json!(id);
                }
                c
            }
            ChannelKind::Slack | ChannelKind::Discord => {
                serde_json::json!({ "webhook_url": self.webhook_url.trim() })
            }
        })
    }

    /// The edit form for a stored channel: every field but the secret, which
    /// stays empty (the page shows its hidden form as a placeholder).
    fn from_row(row: &db::channels::ChannelRow) -> ChannelForm {
        let text = |k: &str| row.config[k].as_str().unwrap_or("").to_string();
        ChannelForm {
            name: row.name.clone(),
            kind: row.kind.as_str().to_string(),
            chat_id: text("chat_id"),
            message_thread_id: row.config["message_thread_id"]
                .as_i64()
                .map(|t| t.to_string())
                .unwrap_or_default(),
            // The secret fields stay empty.
            ..Default::default()
        }
    }
}

/// The config keys the form edits for `kind`. Any other key of a stored
/// config (a Telegram `api_base`, set through the API) is not on the form.
fn form_keys(kind: ChannelKind) -> &'static [&'static str] {
    match kind {
        ChannelKind::Webhook => &["url"],
        ChannelKind::Telegram => &["bot_token", "chat_id", "message_thread_id"],
        ChannelKind::Slack | ChannelKind::Discord => &["webhook_url"],
    }
}

/// The stored config with the edit form's fields laid over it: keys the form
/// does not show are kept, and a form key left out (an emptied topic id) is
/// removed.
fn merge_form_config(
    kind: ChannelKind,
    stored: &serde_json::Value,
    form: serde_json::Value,
) -> serde_json::Value {
    let mut out = stored.clone();
    if let (Some(o), serde_json::Value::Object(f)) = (out.as_object_mut(), form) {
        for k in form_keys(kind) {
            o.remove(*k);
        }
        o.extend(f);
    }
    out
}

/// One form for every kind; only the fields of the chosen kind are used.
impl TryFrom<&ChannelForm> for NewChannel {
    type Error = ServiceError;

    fn try_from(f: &ChannelForm) -> Result<Self, Self::Error> {
        let kind: ChannelKind = f
            .kind
            .parse()
            .map_err(|_| ServiceError::Invalid("unknown channel kind".into()))?;
        Ok(NewChannel {
            name: f.name.clone(),
            kind,
            config: f.config(kind)?,
        })
    }
}

/// Which form this is, set by the handler.
#[derive(Clone)]
enum FormMode {
    New,
    /// Editing a channel: its id and the hidden form of its secret.
    Edit {
        id: Uuid,
        secret_hint: String,
    },
}

impl FormMode {
    fn title(&self) -> &'static str {
        match self {
            FormMode::New => "New channel",
            FormMode::Edit { .. } => "Edit channel",
        }
    }

    fn action(&self) -> String {
        match self {
            FormMode::New => "/channels".into(),
            FormMode::Edit { id, .. } => format!("/channels/{id}"),
        }
    }

    fn is_new(&self) -> bool {
        matches!(self, FormMode::New)
    }

    /// Placeholder for a secret field: the hidden form on edit.
    fn secret_hint(&self) -> &str {
        match self {
            FormMode::New => "",
            FormMode::Edit { secret_hint, .. } => secret_hint,
        }
    }
}

#[derive(Template)]
#[template(path = "channel_form.html")]
struct ChannelFormPage {
    mode: FormMode,
    form: ChannelForm,
    error: Option<String>,
}

impl ChannelFormPage {
    /// Whether to show the fields of `kind`: all kinds on the new form (CSS
    /// hides the others), only the channel's own kind on edit.
    fn shows(&self, kind: &str) -> bool {
        self.mode.is_new() || self.form.kind == kind
    }
}

pub(super) async fn new_channel_page(_s: Session) -> Response {
    render(&ChannelFormPage {
        mode: FormMode::New,
        form: ChannelForm {
            kind: "webhook".into(),
            ..Default::default()
        },
        error: None,
    })
}

pub(super) async fn create_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Form(form): Form<ChannelForm>,
) -> Result<Response, DashboardError> {
    let result = match NewChannel::try_from(&form) {
        Ok(input) => create_channel(&state, input).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(_) => Ok(Redirect::to("/channels").into_response()),
        Err(ServiceError::Invalid(msg)) => Ok(render_status(
            StatusCode::BAD_REQUEST,
            &ChannelFormPage {
                mode: FormMode::New,
                form,
                error: Some(msg),
            },
        )),
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn edit_channel_page(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    let row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ServiceError::NotFound)?;
    let secret = row.config[secret_field(row.kind)].as_str().unwrap_or("");
    Ok(render(&ChannelFormPage {
        mode: FormMode::Edit {
            id,
            secret_hint: redact_value(row.kind, secret),
        },
        form: ChannelForm::from_row(&row),
        error: None,
    }))
}

pub(super) async fn update_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Form(mut form): Form<ChannelForm>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    let row = db::channels::get(&state.pool, id)
        .await?
        .ok_or(ServiceError::NotFound)?;
    // The kind cannot change: it comes from the stored channel, not the form.
    form.kind = row.kind.as_str().to_string();
    let result = match form.config(row.kind) {
        Ok(config) => {
            let changes = ChannelChanges {
                name: Some(form.name.clone()),
                config: Some(merge_form_config(row.kind, &row.config, config)),
            };
            update_channel(&state, id, changes).await.map(|_| ())
        }
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => Ok(Redirect::to("/channels").into_response()),
        Err(ServiceError::Invalid(msg)) => {
            let secret = row.config[secret_field(row.kind)].as_str().unwrap_or("");
            // Never echo a secret back into the page, even one just typed.
            match secret_field(row.kind) {
                "bot_token" => form.bot_token.clear(),
                "webhook_url" => form.webhook_url.clear(),
                _ => form.url.clear(),
            }
            Ok(render_status(
                StatusCode::BAD_REQUEST,
                &ChannelFormPage {
                    mode: FormMode::Edit {
                        id,
                        secret_hint: redact_value(row.kind, secret),
                    },
                    form,
                    error: Some(msg),
                },
            ))
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn delete_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    delete_channel(&state, id).await?;
    Ok(Redirect::to("/channels").into_response())
}

pub(super) async fn test_channel_form(
    _s: Session,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, DashboardError> {
    let id = parse_id(&id).ok_or(ServiceError::NotFound)?;
    // Post/Redirect/Get: answering with a page here would leave the URL at
    // `/channels/{id}/test`, and a reload would send another notification.
    let outcome = match test_channel(&state, id).await {
        Ok(()) => "ok",
        Err(ServiceError::NotFound) => return Err(ServiceError::NotFound.into()),
        Err(e) => {
            tracing::warn!(channel = %id, error = %e, "channel test failed");
            "failed"
        }
    };
    Ok(Redirect::to(&format!("/channels?test={outcome}")).into_response())
}
