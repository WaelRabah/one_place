//! The normalized item vocabulary every plugin emits.
//!
//! One `Item` is one thing that might need your attention: a chat message,
//! an email, a review request, a CI failure. Providers map their native
//! events onto this shape; the host stores it, indexes it, and renders it.
//!
//! Constraint (reviewed, plan revision 3): the host — not the plugin — owns
//! read-state bookkeeping. A plugin never asserts a read-state counter on an
//! item; it only reports `source_unread` as currently seen at the provider.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Identifies one item across the whole app: where it came from and its
/// provider-native id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemKey {
    /// The configured source instance name (e.g. `github-work`).
    pub instance: String,
    /// The provider's stable id for this item (message ts, mail id, PR id…).
    pub native_id: String,
}

impl ItemKey {
    pub fn new(instance: impl Into<String>, native_id: impl Into<String>) -> Self {
        Self {
            instance: instance.into(),
            native_id: native_id.into(),
        }
    }
}

/// What kind of work-communication event this is. Drives filters, badges and
/// rendering in the UI; the set is deliberately small.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    /// A chat message or DM (Slack-style).
    Message,
    /// An email (Outlook / Graph mail).
    Mail,
    /// A direct @-mention of the user.
    Mention,
    /// A code review request or PR/MR update.
    Review,
    /// A CI pipeline/run outcome.
    Ci,
}

impl EventKind {
    /// Short lowercase label for UI badges.
    pub fn label(self) -> &'static str {
        match self {
            Self::Message => "chat",
            Self::Mail => "mail",
            Self::Mention => "mention",
            Self::Review => "review",
            Self::Ci => "ci",
        }
    }
}

/// Item body. `Plain` renders as wrapped text; `Markdown` renders through
/// the host's markdown pipeline. There is deliberately no markup-from-the-
/// provider variant: sources that hand us HTML must convert to Markdown
/// themselves (the graph-mail plugin does), so no web markup ever crosses
/// this boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    Plain(String),
    Markdown(String),
}

impl Body {
    pub fn plain(impl_into_string: impl Into<String>) -> Self {
        Self::Plain(impl_into_string.into())
    }

    pub fn markdown(impl_into_string: impl Into<String>) -> Self {
        Self::Markdown(impl_into_string.into())
    }

    /// The raw text content, regardless of flavor.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Plain(s) | Self::Markdown(s) => s,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    pub fn is_markdown(&self) -> bool {
        matches!(self, Self::Markdown(_))
    }
}

impl Default for Body {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

/// One attachment on an item (metadata only — never the content bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Attachment {
    pub name: String,
    pub size_bytes: Option<i64>,
    pub content_type: Option<String>,
}

/// One normalized work-communication event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    /// Where this item lives.
    pub key: ItemKey,
    /// What kind of event it is.
    pub kind: EventKind,
    /// Who caused it (display name, provider-resolved where possible).
    pub actor: String,
    /// One-line summary (subject, PR title, first line of the message).
    pub title: String,
    /// Full body.
    pub body: Body,
    /// Deep link back to the source.
    pub url: Option<String>,
    /// Items that share a `thread_id` group into one thread in the UI;
    /// `None` means standalone. A thread's parent is the item that is its
    /// own `thread_id`.
    pub thread_id: Option<String>,
    /// Provider-native ordering inside a thread (Slack `ts`, reply index).
    pub thread_order: Option<i64>,
    /// The conversation (channel, DM, mail thread, …) this item belongs
    /// to, where the provider exposes one. `None` means the item is not
    /// part of any conversation grouping; legacy rows and providers that
    /// don't set it keep working (stored JSON without the field
    /// deserializes to `None` via `#[serde(default)]`).
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// Human-readable label for `conversation_id` (e.g. `#eng`), shown
    /// wherever the conversation is named. `None` falls back to the id.
    #[serde(default)]
    pub context_label: Option<String>,
    /// When the event happened at the provider.
    pub occurred_at: DateTime<Utc>,
    /// The provider currently reports this item as unread *there*
    /// (Graph `isRead: false`, GitHub notification `unread: true`).
    pub source_unread: bool,
    /// This item specifically needs the user ("needs you": direct mention,
    /// review requested of them, …). Drives the accent styling.
    pub attention: bool,
    /// Provider folder label (e.g. Graph `inbox`, `sentitems`); `None`
    /// for non-mail items.
    #[serde(default)]
    pub folder: Option<String>,
    /// Recipient display strings (to then cc, where the provider has them).
    #[serde(default)]
    pub recipients: Vec<String>,
    /// Attachments (metadata only).
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

impl Item {
    pub fn new(key: ItemKey, kind: EventKind) -> Self {
        Self {
            key,
            kind,
            actor: String::new(),
            title: String::new(),
            body: Body::default(),
            url: None,
            thread_id: None,
            thread_order: None,
            conversation_id: None,
            context_label: None,
            occurred_at: Utc::now(),
            source_unread: false,
            attention: false,
            folder: None,
            recipients: Vec::new(),
            attachments: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_has_exactly_plain_and_markdown() {
        // Exhaustive match: adding a variant breaks this test.
        for body in [Body::plain("hi"), Body::markdown("*hi*")] {
            match body {
                Body::Plain(s) | Body::Markdown(s) => assert!(!s.is_empty()),
            }
        }
        assert!(Body::markdown("**bold**").is_markdown());
        assert!(!Body::plain("x").is_markdown());
    }

    #[test]
    fn event_kind_labels_are_stable() {
        assert_eq!(EventKind::Mention.label(), "mention");
        assert_eq!(EventKind::Ci.label(), "ci");
    }

    #[test]
    fn item_defaults_conversation_fields_to_none() {
        let item = Item::new(ItemKey::new("slack", "1"), EventKind::Message);
        assert_eq!(item.conversation_id, None);
        assert_eq!(item.context_label, None);
    }

    #[test]
    fn item_deserializes_without_conversation_fields() {
        // Pre-0002 stored JSON: no conversation_id/context_label keys.
        // Back-compat: both default to None instead of failing.
        let json = r#"{
            "key": {"instance": "slack", "native_id": "1"},
            "kind": "message",
            "actor": "Wael",
            "title": "hi",
            "body": {"Plain": "hello"},
            "url": null,
            "thread_id": null,
            "thread_order": null,
            "occurred_at": "2026-12-19T01:00:00.000Z",
            "source_unread": true,
            "attention": false
        }"#;
        let item: Item = serde_json::from_str(json).expect("legacy JSON");
        assert_eq!(item.conversation_id, None);
        assert_eq!(item.context_label, None);
        assert_eq!(item.actor, "Wael");
    }

    #[test]
    fn item_serializes_conversation_fields() {
        let mut item = Item::new(ItemKey::new("slack-acme", "C1:1"), EventKind::Message);
        item.conversation_id = Some("C1".into());
        item.context_label = Some("#eng".into());
        let json = serde_json::to_value(&item).expect("serialize");
        assert_eq!(
            json.get("conversation_id").and_then(|v| v.as_str()),
            Some("C1")
        );
        assert_eq!(
            json.get("context_label").and_then(|v| v.as_str()),
            Some("#eng")
        );
        let back: Item = serde_json::from_value(json).expect("roundtrip");
        assert_eq!(back.conversation_id.as_deref(), Some("C1"));
        assert_eq!(back.context_label.as_deref(), Some("#eng"));
    }

    #[test]
    fn old_json_without_new_fields_still_deserializes() {
        // Pre-folder/recipients/attachments payload: the new fields default.
        let old = r#"{
            "key": {"instance": "work-mail", "native_id": "m1"},
            "kind": "mail",
            "actor": "Dana Chen",
            "title": "Q4 planning",
            "body": {"Markdown": "see attachment"},
            "url": null,
            "thread_id": "conv-1",
            "thread_order": 0,
            "occurred_at": "2026-12-18T09:30:00Z",
            "source_unread": true,
            "attention": false
        }"#;
        let item: Item = serde_json::from_str(old).expect("old JSON parses");
        assert_eq!(item.folder, None);
        assert!(item.recipients.is_empty());
        assert!(item.attachments.is_empty());
    }

    #[test]
    fn new_fields_roundtrip_serde() {
        let mut item = Item::new(ItemKey::new("work-mail", "m2"), EventKind::Mail);
        item.folder = Some("sentitems".into());
        item.recipients = vec!["Pat Doe".into(), "boss@acme.io".into()];
        item.attachments = vec![Attachment {
            name: "report.pdf".into(),
            size_bytes: Some(123_456),
            content_type: Some("application/pdf".into()),
        }];
        let json = serde_json::to_string(&item).expect("serializes");
        let back: Item = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back.folder.as_deref(), Some("sentitems"));
        assert_eq!(back.recipients, item.recipients);
        assert_eq!(back.attachments, item.attachments);
    }

    #[test]
    fn item_new_defaults_folder_recipients_attachments() {
        let item = Item::new(ItemKey::new("a", "1"), EventKind::Message);
        assert_eq!(item.folder, None);
        assert!(item.recipients.is_empty());
        assert!(item.attachments.is_empty());
    }

    #[test]
    fn item_keys_hash_by_instance_and_native_id() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        assert!(set.insert(ItemKey::new("a", "1")));
        assert!(!set.insert(ItemKey::new("a", "1")));
        assert!(set.insert(ItemKey::new("b", "1")));
    }
}
