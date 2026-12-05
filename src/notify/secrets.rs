//! The secret in each channel config, hidden when the config is shown and
//! kept when an update leaves it out.
//!
//! Every channel kind has one field that grants the right to post:
//!
//! | kind       | field         | shown as                                         |
//! |------------|---------------|--------------------------------------------------|
//! | `telegram` | `bot_token`   | `123456:***` (the bot's public id is kept)       |
//! | `slack`    | `webhook_url` | the last path segment (the key) is `***`         |
//! | `discord`  | `webhook_url` | the same; a `?thread_id=` query is kept          |
//! | `webhook`  | `url`         | query values and a password are `***`            |
//!
//! A generic webhook's path is shown as stored: it may hold a key, but it is
//! also the only way to tell two receivers apart. Put a webhook's secret in
//! the query (`?token=…`) to have it hidden.
//!
//! The API and the dashboard only ever show the hidden form. An update that
//! sends that form back, or leaves the field out or empty, keeps the stored
//! secret (`keep_secrets`), so a client can read a channel, change one field
//! and send it back. A config whose secret still contains `***` after that is
//! refused (`refuse_redacted`), so the hidden form is never stored.
//!
//! Rust concepts shown here:
//! - `match` on an enum to pick a field name and a rule per kind.
//! - `reqwest::Url` (the `url` crate) to edit a URL's parts instead of slicing
//!   strings.
//! - `serde_json::Value` edited in place through `as_object_mut`.

use reqwest::Url;
use serde_json::{Value, json};

use super::NotifyError;
use crate::db::channels::ChannelKind;

/// What stands in for a hidden secret.
pub const REDACTED: &str = "***";

/// The config field that holds the kind's secret.
pub fn secret_field(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Telegram => "bot_token",
        ChannelKind::Slack | ChannelKind::Discord => "webhook_url",
        ChannelKind::Webhook => "url",
    }
}

/// `value` (the kind's secret field) with its secret part hidden.
pub fn redact_value(kind: ChannelKind, value: &str) -> String {
    match kind {
        ChannelKind::Telegram => match value.split_once(':') {
            Some((bot_id, _)) => format!("{bot_id}:{REDACTED}"),
            None => REDACTED.to_string(),
        },
        ChannelKind::Slack | ChannelKind::Discord => {
            let Ok(mut url) = Url::parse(value) else {
                return REDACTED.to_string();
            };
            let mut segments: Vec<String> = url
                .path_segments()
                .map(|s| s.filter(|p| !p.is_empty()).map(String::from).collect())
                .unwrap_or_default();
            match segments.last_mut() {
                Some(last) => *last = REDACTED.to_string(),
                None => return REDACTED.to_string(),
            }
            url.set_path(&segments.join("/"));
            url.to_string()
        }
        ChannelKind::Webhook => {
            let Ok(mut url) = Url::parse(value) else {
                return REDACTED.to_string();
            };
            if url.password().is_some() {
                let _ = url.set_password(Some(REDACTED));
            }
            if url.query().is_some() {
                let pairs: Vec<(String, String)> = url
                    .query_pairs()
                    .map(|(k, _)| (k.into_owned(), REDACTED.to_string()))
                    .collect();
                url.query_pairs_mut().clear().extend_pairs(pairs);
            }
            url.to_string()
        }
    }
}

/// A config as the API and the dashboard show it: its secret hidden.
pub fn redact_config(kind: ChannelKind, config: &Value) -> Value {
    let mut out = config.clone();
    let field = secret_field(kind);
    if let Some(v) = out.get(field).and_then(Value::as_str) {
        out[field] = json!(redact_value(kind, v));
    }
    out
}

/// `new` with the stored secret put back where `new` leaves it out, sends it
/// empty, or sends the hidden form `redact_config` showed.
pub fn keep_secrets(kind: ChannelKind, old: &Value, mut new: Value) -> Value {
    let field = secret_field(kind);
    let Some(old_secret) = old.get(field).and_then(Value::as_str) else {
        return new;
    };
    let keep = match new.get(field) {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty() || *s == redact_value(kind, old_secret),
        Some(_) => false,
    };
    if keep && let Some(obj) = new.as_object_mut() {
        obj.insert(field.into(), json!(old_secret));
    }
    new
}

/// Refuse a config whose secret is (or contains) the hidden form: storing it
/// would leave a channel that can never deliver.
pub fn refuse_redacted(kind: ChannelKind, config: &Value) -> Result<(), NotifyError> {
    let field = secret_field(kind);
    match config.get(field).and_then(Value::as_str) {
        Some(v) if v.contains(REDACTED) => Err(NotifyError::InvalidConfig(format!(
            "{field} is the hidden form shown by ferroping; send the real value"
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_hides_its_secret() {
        let cases = [
            (ChannelKind::Telegram, "123456:ABC-def", "123456:***"),
            (ChannelKind::Telegram, "nocolon", "***"),
            (
                ChannelKind::Slack,
                "https://hooks.slack.com/services/T0/B0/SECRET",
                "https://hooks.slack.com/services/T0/B0/***",
            ),
            (
                ChannelKind::Discord,
                "https://discord.com/api/webhooks/123/SECRET?thread_id=9",
                "https://discord.com/api/webhooks/123/***?thread_id=9",
            ),
            (
                ChannelKind::Webhook,
                "https://user:pw@example.com/hook?token=SECRET&x=1",
                "https://user:***@example.com/hook?token=***&x=***",
            ),
            (
                ChannelKind::Webhook,
                "https://example.com/hook",
                "https://example.com/hook",
            ),
            (ChannelKind::Slack, "not a url", "***"),
        ];
        for (kind, stored, shown) in cases {
            assert_eq!(redact_value(kind, stored), shown, "{kind:?} {stored}");
        }
    }

    #[test]
    fn updates_keep_the_secret_unless_a_new_one_is_sent() {
        let slack = ChannelKind::Slack;
        let old = json!({"webhook_url": "https://hooks.slack.com/services/T0/B0/SECRET"});
        let shown = redact_config(slack, &old);
        assert_eq!(keep_secrets(slack, &old, shown), old);
        assert_eq!(keep_secrets(slack, &old, json!({})), old);
        assert_eq!(keep_secrets(slack, &old, json!({"webhook_url": ""})), old);
        let new = json!({"webhook_url": "https://hooks.slack.com/services/T0/B0/NEW"});
        assert_eq!(keep_secrets(slack, &old, new.clone()), new);
    }

    #[test]
    fn the_hidden_form_is_refused() {
        let hidden = json!({"webhook_url": "https://discord.com/api/webhooks/1/***"});
        assert!(refuse_redacted(ChannelKind::Discord, &hidden).is_err());
        let real = json!({"webhook_url": "https://discord.com/api/webhooks/1/abc"});
        assert!(refuse_redacted(ChannelKind::Discord, &real).is_ok());
    }
}
