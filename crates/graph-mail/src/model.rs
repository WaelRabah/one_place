//! Wire types for Microsoft Graph mail and OAuth, and their mapping
//! into the normalized `Item` vocabulary.

use chrono::{DateTime, Utc};
use one_place_sdk::item::{Attachment, Body, EventKind, Item, ItemKey};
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
    /// Legacy single-folder option. When `folders` is non-empty it
    /// supersedes `folder`. Unlike the historical serde default of
    /// `"inbox"`, an absent or blank `folder` with `folders` configured
    /// means "unknown" — see [`GraphOptions::legacy_folder`].
    #[serde(default)]
    pub folder: Option<String>,
    /// Mail folders to mirror. When non-empty this supersedes `folder`;
    /// entries are trimmed, blanks dropped, and duplicates removed in
    /// order.
    #[serde(default)]
    pub folders: Vec<String>,
}

impl GraphOptions {
    /// `folders` after trimming, dropping blanks, skipping names that
    /// break cursor paths (with a warning), and de-duplicating in
    /// order. The legacy `folder` fallback is NOT applied —
    /// [`GraphOptions::folder_list`] does that.
    fn configured_folders(&self) -> Vec<String> {
        fn usable(folder: &str) -> bool {
            !folder.is_empty() && !folder.contains('.') && !folder.contains('/')
        }
        let mut folders: Vec<String> = Vec::new();
        for folder in &self.folders {
            let folder = folder.trim();
            if !usable(folder) {
                if !folder.is_empty() {
                    tracing::warn!(
                        "graph-mail: skipping folder {folder:?} \
                         (names containing '.' or '/' break cursor paths)"
                    );
                }
                continue;
            }
            if !folders.iter().any(|seen| seen == folder) {
                folders.push(folder.to_owned());
            }
        }
        folders
    }

    /// The folder that owned the legacy single `folder` config (and so
    /// any legacy top-level `delta_link` it left in the cursor): the
    /// explicit `folder` option when set and non-blank; `Some("inbox")`
    /// for a legacy single-folder config without a usable `folder`
    /// option (the historical default); `None` once `folders` are
    /// configured and `folder` was dropped — the owner is unknown and
    /// must NOT be assumed to be `"inbox"`.
    pub fn legacy_folder(&self) -> Option<String> {
        if let Some(folder) = self
            .folder
            .as_deref()
            .map(str::trim)
            .filter(|folder| !folder.is_empty())
        {
            return Some(folder.to_owned());
        }
        if self.configured_folders().is_empty() {
            return Some("inbox".to_owned());
        }
        None
    }

    /// Mail folders to mirror: `folders` (trimmed, blanks dropped,
    /// de-duplicated preserving order) when it yields anything, else the
    /// legacy single `folder` (or `inbox` when it is absent/blank).
    ///
    /// Names containing `.` or `/` are skipped (with a warning): cursor
    /// links are addressed by dotted path (`folders.{folder}.delta_link`),
    /// so a dotted name would collide with / corrupt other folders'
    /// entries, and a slashed name is not a single Graph path segment.
    pub fn folder_list(&self) -> Vec<String> {
        let mut folders = self.configured_folders();
        if folders.is_empty() {
            match self
                .folder
                .as_deref()
                .map(str::trim)
                .filter(|legacy| !legacy.is_empty())
            {
                Some(legacy) if !legacy.contains('.') && !legacy.contains('/') => {
                    folders.push(legacy.to_owned());
                }
                Some(legacy) => {
                    tracing::warn!(
                        "graph-mail: legacy folder {legacy:?} unusable \
                         (contains '.' or '/'); falling back to 'inbox'"
                    );
                    folders.push("inbox".to_owned());
                }
                None => folders.push("inbox".to_owned()),
            }
        }
        folders
    }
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

/// OAuth scopes requested. Read-only v1: mail read + refresh tokens.
pub const SCOPES: &str = "offline_access Mail.Read";

/// One `/me/messages` entry (only the fields we mirror). Graph speaks
/// camelCase. `receivedDateTime` is optional: Graph can omit or null
/// it, and the sent-time fallback in [`map_mail`] then stands in
/// instead of the whole message failing to deserialize and being
/// dropped.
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
    #[serde(default)]
    pub received_date_time: Option<String>,
    #[serde(default)]
    pub is_read: bool,
    #[serde(default)]
    pub web_link: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub importance: Option<String>,
    #[serde(default)]
    pub to_recipients: Vec<RawRecipient>,
    #[serde(default)]
    pub cc_recipients: Vec<RawRecipient>,
    #[serde(default)]
    pub has_attachments: bool,
    #[serde(default)]
    pub attachments: Vec<RawAttachment>,
    #[serde(default)]
    pub sent_date_time: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawAttachment {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default, rename = "contentType")]
    pub content_type: Option<String>,
    #[serde(default)]
    pub is_inline: bool,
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
    /// Received time as our normalized timestamp; `None` when Graph
    /// omitted/nulls it or it is unparseable — [`map_mail`] then falls
    /// back to [`RawMessage::sent`].
    pub fn received(&self) -> Option<DateTime<Utc>> {
        self.received_date_time
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
    }

    /// Sent time as our normalized timestamp.
    pub fn sent(&self) -> Option<DateTime<Utc>> {
        self.sent_date_time
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc))
    }

    /// To then Cc display strings (name preferred over address); empties
    /// skipped.
    pub fn recipients_display(&self) -> Vec<String> {
        let mut out = Vec::new();
        for recipient in self.to_recipients.iter().chain(&self.cc_recipients) {
            if let Some(display) = recipient.email_address.as_ref().and_then(|a| {
                a.name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .or_else(|| a.address.clone().filter(|s| !s.trim().is_empty()))
            }) {
                out.push(display);
            }
        }
        out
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
pub fn map_mail(instance: &str, folder: &str, raw: &RawMessage) -> Item {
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
    let occurred = raw.received().or_else(|| raw.sent());
    item.thread_order = occurred.map(|t| t.timestamp_millis()).or(Some(0));
    item.occurred_at = occurred.unwrap_or_else(Utc::now);
    item.source_unread = !raw.is_read;
    item.attention = raw.importance.as_deref() == Some("high");
    item.folder = Some(folder.to_owned());
    item.recipients = raw.recipients_display();
    item.attachments = raw
        .attachments
        .iter()
        .filter(|a| !a.is_inline)
        .map(|a| Attachment {
            name: a.name.clone().unwrap_or_else(|| "attachment".into()),
            size_bytes: a.size,
            content_type: a.content_type.clone(),
        })
        .collect();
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
            received_date_time: Some("2026-12-18T09:30:00Z".into()),
            is_read: read,
            web_link: Some(format!("https://outlook.office.com/webmail/{id}")),
            conversation_id: Some("conv-1".into()),
            importance: None,
            to_recipients: Vec::new(),
            cc_recipients: Vec::new(),
            has_attachments: false,
            attachments: Vec::new(),
            sent_date_time: None,
        }
    }

    #[test]
    fn maps_unread_mail_with_subject_and_threading() {
        let item = map_mail(
            "work-mail",
            "inbox",
            &mail("m1", Some("Q4 planning"), None, false),
        );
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
        let item = map_mail("work-mail", "inbox", &raw);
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
        let item = map_mail("work-mail", "inbox", &raw);
        assert!(item.body.is_markdown());
        assert_eq!(item.body.as_str(), "hello **world** & welcome");
    }

    fn recipient(name: Option<&str>, address: Option<&str>) -> RawRecipient {
        RawRecipient {
            email_address: Some(RawEmailAddress {
                name: name.map(str::to_owned),
                address: address.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn folder_recipients_and_attachments_land_on_item() {
        let mut raw = mail("m4", Some("Q4 planning"), None, false);
        raw.to_recipients = vec![
            recipient(Some("Pat Doe"), Some("pat@acme.io")),
            recipient(None, Some("team@acme.io")),
            recipient(Some(""), Some("")),
        ];
        raw.cc_recipients = vec![recipient(None, Some("boss@acme.io"))];
        raw.has_attachments = true;
        raw.attachments = vec![
            RawAttachment {
                name: Some("report.pdf".into()),
                size: Some(123_456),
                content_type: Some("application/pdf".into()),
                is_inline: false,
            },
            RawAttachment {
                name: Some("logo.png".into()),
                size: Some(789),
                content_type: Some("image/png".into()),
                is_inline: true,
            },
            RawAttachment {
                name: None,
                size: None,
                content_type: None,
                is_inline: false,
            },
        ];
        let item = map_mail("work-mail", "sentitems", &raw);
        assert_eq!(item.folder.as_deref(), Some("sentitems"));
        assert_eq!(
            item.recipients,
            vec![
                "Pat Doe".to_owned(),
                "team@acme.io".to_owned(),
                "boss@acme.io".to_owned()
            ]
        );
        assert_eq!(
            item.attachments,
            vec![
                Attachment {
                    name: "report.pdf".into(),
                    size_bytes: Some(123_456),
                    content_type: Some("application/pdf".into()),
                },
                Attachment {
                    name: "attachment".into(),
                    size_bytes: None,
                    content_type: None,
                },
            ],
            "inline attachments excluded, unnamed falls back to `attachment`"
        );
    }

    #[test]
    fn received_wins_over_sent_for_occurred_at() {
        let mut raw = mail("m5", Some("both timestamps"), None, true);
        raw.sent_date_time = Some("2026-12-17T08:00:00Z".into());
        let item = map_mail("work-mail", "inbox", &raw);
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-18T09:30:00+00:00");
        assert_eq!(item.thread_order, Some(item.occurred_at.timestamp_millis()));
    }

    #[test]
    fn sent_stands_in_when_received_unparseable() {
        let mut raw = mail("m6", Some("sent only"), None, true);
        raw.received_date_time = Some(String::new());
        raw.sent_date_time = Some("2026-12-17T08:15:00Z".into());
        let item = map_mail("work-mail", "sentitems", &raw);
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-17T08:15:00+00:00");
        assert_eq!(item.thread_order, Some(item.occurred_at.timestamp_millis()));
    }

    fn options(folders: Option<&[&str]>, folder: Option<&str>) -> GraphOptions {
        let mut json = serde_json::json!({
            "tenant_id": "t-tenant",
            "client_id": "c-client",
        });
        if let Some(folder) = folder {
            json["folder"] = serde_json::json!(folder);
        }
        if let Some(folders) = folders {
            json["folders"] = serde_json::json!(folders);
        }
        serde_json::from_value(json).expect("options parse")
    }

    #[test]
    fn folder_list_falls_back_to_legacy_folder() {
        assert_eq!(options(None, None).folder_list(), vec!["inbox"]);
        assert_eq!(
            options(None, Some("archive")).folder_list(),
            vec!["archive"]
        );
        assert_eq!(
            options(Some(&[]), Some("archive")).folder_list(),
            vec!["archive"]
        );
        assert_eq!(
            options(Some(&["", "   "]), None).folder_list(),
            vec!["inbox"],
            "blank entries fall back to the legacy folder"
        );
    }

    #[test]
    fn folder_list_trims_filters_and_dedups_in_order() {
        let opts = options(
            Some(&[" inbox ", "sentitems", "inbox", "", "sentitems ", "archive"]),
            Some("legacy-ignored"),
        );
        assert_eq!(opts.folder_list(), vec!["inbox", "sentitems", "archive"]);
    }

    #[test]
    fn folder_list_skips_names_with_dot_or_slash() {
        // Dotted cursor paths (folders.{folder}.delta_link) would
        // collide/corrupt with a '.' in the name; '/' is not a single
        // Graph path segment. Both are skipped, in order with the rest.
        let opts = options(
            Some(&["inbox", "my.folder", "a/b", "sentitems"]),
            Some("legacy-ignored"),
        );
        assert_eq!(
            opts.folder_list(),
            vec!["inbox", "sentitems"],
            "dotted/slashed names skipped, usable names kept in order"
        );

        // All names unusable → the legacy folder stands in.
        let opts = options(Some(&["my.folder", "a/b"]), Some("archive"));
        assert_eq!(opts.folder_list(), vec!["archive"]);

        // Legacy folder itself dotted → safe default.
        let opts = options(None, Some("my.folder"));
        assert_eq!(opts.folder_list(), vec!["inbox"]);
    }

    #[test]
    fn legacy_folder_distinguishes_omitted_from_inbox() {
        // Explicit folder: trimmed and honored.
        assert_eq!(
            options(None, Some(" archive ")).legacy_folder().as_deref(),
            Some("archive")
        );
        // Folders configured + folder dropped or blank → unknown,
        // NOT inbox: a dropped `folder` line must never re-file the
        // legacy link under inbox.
        assert_eq!(
            options(Some(&["inbox", "archive"]), None).legacy_folder(),
            None
        );
        assert_eq!(
            options(Some(&["inbox"]), Some("   ")).legacy_folder(),
            None,
            "blank folder line reads as dropped"
        );
        // Legacy single-folder configs without a `folder` option keep
        // the historical inbox default.
        assert_eq!(
            options(None, None).legacy_folder().as_deref(),
            Some("inbox")
        );
        assert_eq!(
            options(Some(&[]), None).legacy_folder().as_deref(),
            Some("inbox")
        );
        assert_eq!(
            options(Some(&["", "   "]), None).legacy_folder().as_deref(),
            Some("inbox"),
            "blanks-only folders config is still a legacy config"
        );
    }

    #[test]
    fn wire_json_parses_new_fields() {
        let raw: RawMessage = serde_json::from_str(
            r#"{
                "id": "m7",
                "subject": "wire",
                "receivedDateTime": "2026-12-18T09:30:00Z",
                "sentDateTime": "2026-12-18T09:29:00Z",
                "isRead": false,
                "hasAttachments": true,
                "toRecipients": [
                    {"emailAddress": {"name": "Pat Doe", "address": "pat@acme.io"}}
                ],
                "ccRecipients": [
                    {"emailAddress": {"address": "boss@acme.io"}}
                ],
                "attachments": [
                    {"name": "a.pdf", "size": 42, "contentType": "application/pdf", "isInline": false},
                    {"name": "img.png", "size": 7, "contentType": "image/png", "isInline": true}
                ]
            }"#,
        )
        .expect("wire JSON parses");
        let item = map_mail("work-mail", "inbox", &raw);
        assert_eq!(item.folder.as_deref(), Some("inbox"));
        assert_eq!(
            item.recipients,
            vec!["Pat Doe".to_owned(), "boss@acme.io".to_owned()]
        );
        assert_eq!(item.attachments.len(), 1);
        assert_eq!(item.attachments[0].name, "a.pdf");
        assert_eq!(item.attachments[0].size_bytes, Some(42));
        assert_eq!(
            item.attachments[0].content_type.as_deref(),
            Some("application/pdf")
        );
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-18T09:30:00+00:00");
    }

    #[test]
    fn omitted_received_date_time_falls_back_to_sent() {
        // No receivedDateTime key at all: previously this failed the
        // whole deserialize and the message was dropped, even though
        // sentDateTime carries a usable timestamp.
        let raw: RawMessage = serde_json::from_str(
            r#"{
                "id": "m8",
                "subject": "no received stamp",
                "sentDateTime": "2026-12-17T08:15:00Z",
                "isRead": false
            }"#,
        )
        .expect("payload without receivedDateTime must deserialize");
        assert_eq!(raw.received_date_time, None);
        let item = map_mail("work-mail", "sentitems", &raw);
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-17T08:15:00+00:00");
        assert_eq!(item.thread_order, Some(item.occurred_at.timestamp_millis()));
    }

    #[test]
    fn null_received_date_time_falls_back_to_sent() {
        let raw: RawMessage = serde_json::from_str(
            r#"{
                "id": "m9",
                "subject": "null received stamp",
                "receivedDateTime": null,
                "sentDateTime": "2026-12-17T09:45:00Z",
                "isRead": true
            }"#,
        )
        .expect("payload with null receivedDateTime must deserialize");
        assert_eq!(raw.received_date_time, None);
        let item = map_mail("work-mail", "inbox", &raw);
        assert_eq!(item.occurred_at.to_rfc3339(), "2026-12-17T09:45:00+00:00");
        assert_eq!(item.thread_order, Some(item.occurred_at.timestamp_millis()));
    }
}
