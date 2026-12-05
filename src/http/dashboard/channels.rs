//! The notification channel pages: list, add, delete and send-a-test.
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
use crate::service::ServiceError;
use crate::service::channels::{NewChannel, create_channel, delete_channel, test_channel};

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

/// One form for every kind; only the fields of the chosen kind are used.
impl TryFrom<&ChannelForm> for NewChannel {
    type Error = ServiceError;

    fn try_from(f: &ChannelForm) -> Result<Self, Self::Error> {
        let kind: ChannelKind = f
            .kind
            .parse()
            .map_err(|_| ServiceError::Invalid("unknown channel kind".into()))?;
        let config = match kind {
            ChannelKind::Webhook => serde_json::json!({ "url": f.url.trim() }),
            ChannelKind::Telegram => {
                let mut c = serde_json::json!({
                    "bot_token": f.bot_token.trim(),
                    "chat_id": f.chat_id.trim(),
                });
                let topic = f.message_thread_id.trim();
                if !topic.is_empty() {
                    let id: i64 = topic
                        .parse()
                        .map_err(|_| ServiceError::Invalid("topic id must be a number".into()))?;
                    c["message_thread_id"] = serde_json::json!(id);
                }
                c
            }
            ChannelKind::Slack | ChannelKind::Discord => {
                serde_json::json!({ "webhook_url": f.webhook_url.trim() })
            }
        };
        Ok(NewChannel {
            name: f.name.clone(),
            kind,
            config,
        })
    }
}

#[derive(Template)]
#[template(path = "channel_form.html")]
struct ChannelFormPage {
    form: ChannelForm,
    error: Option<String>,
}

pub(super) async fn new_channel_page(_s: Session) -> Response {
    render(&ChannelFormPage {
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
                form,
                error: Some(msg),
            },
        )),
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
