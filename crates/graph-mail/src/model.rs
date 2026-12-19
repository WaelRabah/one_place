//! Wire types for Microsoft Graph mail and OAuth, and their mapping
//! into the normalized `Item` vocabulary.

use chrono::{DateTime, Utc};
use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
use serde::Deserialize;

/// Typed `[sources.X]` options.
#[derive(Debug, Clone, Deserialize)]
pub struct GraphOptions {
    /// Azure AD tenant id (or `common` for multi-tenant apps).
    pub tenant_id: String,
    /// Azure app registration client id (public client, no secret).
    pub client_id: String,
    /// Login endpoint, overridable for tests. Default
    /// `https://login.microsoftonline.com`.
    #[serde(default = "default_auth_base")]
    pub auth_base: String,
    /// Graph endpoint, overridable for tests (sovereign clouds,
    /// fakes). Default `https://graph.microsoft.com`.
    #[serde(default = "default_graph_base")]
    pub graph_base: String,
    /// Delta poll cadence in seconds; default 60.
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
    /// Page size for snapshot and delta requests; default 50.
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    /// Backfill bound: messages fetched by the initial snapshot.
    /// Default 500.
    #[serde(default = "default_max_backfill")]
    pub max_backfill: usize,
    /// Well-known folder name to mirror; default `inbox`.
    #[serde(default = "default_folder")]
    pub folder: String,
}

fn default_auth_base() -> String {
    "https://login.microsoftonline.com".to_owned()
}

fn default_graph_base() -> String {
    "https://graph.microsoft.com".to_owned()
}

fn default_poll_secs() -> u64 {
    60
}

fn default_page_size() -> usize {
    50
}

fn default_max_backfill() -> usize {
    500
}

fn default_folder() -> String {
    "inbox".to_owned()
}

/// OAuth scopes requested. Read-only v1: mail read + refresh tokens.
pub const SCOPES: &str = "offline_access Mail.Read";

/// One `/me/messages` entry (only the fields we mirror). Graph speaks
/// camelCase; `receivedDateTime` is required so a wire mismatch fails
/// loudly instead of silently defaulting.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawMessage {
    pub id: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub body: Option<RawBody>,
    #[serde(default)]
    pub from: Option<RawRecipient>,
    pub received_date_time: String,
    #[serde(default)]
    pub is_read: bool,
    #[serde(default)]
    pub web_link: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub importance: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawBody {
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawRecipient {
    #[serde(default)]
    pub email_address: Option<RawEmailAddress>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEmailAddress {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
}

/// Successful token responses (device-code completion and refresh).
#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    pub expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

/// The `devicecode` endpoint response.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    5
}

impl RawMessage {
    /// Received time as our normalized timestamp.
    pub fn received(&self) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(&self.received_date_time)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }

    /// The sender, preferring display name over bare address.
    pub fn sender(&self) -> String {
        self.from
            .as_ref()
            .and_then(|f| f.email_address.as_ref())
            .and_then(|a| {
                a.name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .or_else(|| a.address.clone())
            })
            .unwrap_or_else(|| "unknown sender".into())
    }
}

/// Map one Graph message to an item. Read state mirrors the provider
/// (`isRead`); "high importance" is what asks for attention.
pub fn map_mail(instance: &str, raw: &RawMessage) -> Item {
    let mut item = Item::new(ItemKey::new(instance, raw.id.clone()), EventKind::Mail);
    item.actor = raw.sender();
    item.title = raw
        .subject
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "(no subject)".into());
    item.body = match raw.body.as_ref().map(|b| b.content_type.as_str()) {
        Some("text") => Body::plain(raw.body.as_ref().expect("checked").content.clone()),
        // HTML converts to Markdown here — no web markup crosses the
        // plugin boundary (SDK contract, step 15).
        _ => Body::markdown(crate::html::html_to_markdown(
            raw.body.as_ref().map(|b| b.content.as_str()).unwrap_or(""),
        )),
    };
    item.url = raw.web_link.clone();
    item.thread_id = Some(
        raw.conversation_id
            .clone()
            .unwrap_or_else(|| raw.id.clone()),
    );
    item.thread_order = raw.received().map(|t| t.timestamp_millis()).or(Some(0));
    item.occurred_at = raw.received().unwrap_or_else(Utc::now);
    item.source_unread = !raw.is_read;
    item.attention = raw.importance.as_deref() == Some("high");
    item
}

/// Tiny helpers used by the tests and the plugin's own parsing.
#[cfg(test)]
mod tests {
    use super::*;

    fn mail(id: &str, subject: Option<&str>, from: Option<&str>, read: bool) -> RawMessage {
        RawMessage {
            id: id.into(),
            subject: subject.map(str::to_owned),
            body: Some(RawBody {
                content_type: "text".into(),
                content: "see attachment".into(),
            }),
            from: Some(RawRecipient {
                email_address: Some(RawEmailAddress {
                    name: Some("Dana Chen".into()),
                    address: Some(from.unwrap_or("dana@acme.io").into()),
                }),
            }),
            received_date_time: "2026-12-18T09:30:00Z".into(),
            is_read: read,
            web_link: Some(format!("https://outlook.office.com/webmail/{id}")),
            conversation_id: Some("conv-1".into()),
            importance: None,
        }
    }

    #[test]
    fn maps_unread_mail_with_subject_and_threading() {
        let item = map_mail("work-mail", &mail("m1", Some("Q4 planning"), None, false));
        assert_eq!(item.kind, EventKind::Mail);
        assert_eq!(item.title, "Q4 planning");
        assert_eq!(item.actor, "Dana Chen");
        assert!(item.source_unread);
        assert!(!item.attention);
        assert_eq!(item.thread_id.as_deref(), Some("conv-1"));
        assert!(item.body.as_str().contains("attachment"));
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-18T09:30:00+00:00");
    }

    #[test]
    fn maps_read_high_importance_mail() {
        let mut raw = mail("m2", None, None, true);
        raw.importance = Some("high".into());
        let item = map_mail("work-mail", &raw);
        assert!(!item.source_unread, "read at the provider");
        assert!(item.attention, "high importance needs you");
        assert_eq!(item.title, "(no subject)");
    }

    #[test]
    fn html_body_converts_to_markdown() {
        let mut raw = mail("m3", Some("rendered newsletter"), None, false);
        raw.body = Some(RawBody {
            content_type: "html".into(),
            content: "<p>hello <b>world</b> &amp; welcome</p>".into(),
        });
        let item = map_mail("work-mail", &raw);
        assert!(item.body.is_markdown());
        assert_eq!(item.body.as_str(), "hello **world** & welcome");
    }
}
