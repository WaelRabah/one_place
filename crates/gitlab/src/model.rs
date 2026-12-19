//! Wire types for the GitLab Todos API and their mapping into the
//! normalized `Item` vocabulary.

use chrono::{DateTime, Utc};
use one_place_sdk::item::{EventKind, Item, ItemKey};
use serde::Deserialize;

/// One element of `GET /api/v4/todos`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawTodo {
    pub id: i64,
    pub project: TodoProject,
    pub action_name: String,
    pub author: TodoAuthor,
    #[serde(default)]
    pub target: Option<TodoTarget>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TodoProject {
    pub name: String,
    pub web_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TodoAuthor {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TodoTarget {
    #[serde(default)]
    pub iid: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub web_url: Option<String>,
}

/// A plugin's typed `[sources.X]` options.
#[derive(Debug, Clone, Deserialize)]
pub struct GitLabOptions {
    /// Self-managed GitLab base, e.g. `https://gitlab.acme.io`. Default:
    /// gitlab.com.
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// Poll cadence in seconds; default 60, floor 30.
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
    /// Page size; default 50 (GitLab caps at 100).
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}

fn default_base_url() -> String {
    "https://gitlab.com".to_owned()
}

fn default_poll_secs() -> u64 {
    60
}

fn default_page_size() -> u32 {
    50
}

impl Default for GitLabOptions {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            poll_secs: default_poll_secs(),
            page_size: default_page_size(),
        }
    }
}

impl GitLabOptions {
    pub fn api_base(&self) -> String {
        format!("{}/api/v4", self.base_url.trim_end_matches('/'))
    }
}

/// GitLab todo actions: does this one need the user?
fn action_is_attention(action: &str) -> bool {
    matches!(
        action,
        "mentioned"
            | "directly_addressed"
            | "review_requested"
            | "assigned"
            | "approval_required"
            | "merge_train_processed"
    )
}

fn kind_of(action: &str) -> EventKind {
    match action {
        "mentioned" | "directly_addressed" => EventKind::Mention,
        "review_requested" | "approval_required" => EventKind::Review,
        "build_failed" => EventKind::Ci,
        _ => EventKind::Message,
    }
}

/// Map one raw todo to the normalized item.
pub fn map_todo(instance: &str, raw: &RawTodo) -> Item {
    let kind = kind_of(&raw.action_name);
    let mut item = Item::new(ItemKey::new(instance, raw.id.to_string()), kind);
    item.actor = if raw.author.name.is_empty() {
        raw.project.name.clone()
    } else {
        raw.author.name.clone()
    };
    item.title = raw
        .target
        .as_ref()
        .and_then(|t| t.title.clone())
        .unwrap_or_else(|| format!("{} needs attention", raw.project.name));
    item.body = one_place_sdk::item::Body::plain(format!(
        "Action: `{}` · project `{}`",
        raw.action_name, raw.project.name
    ));
    item.url = Some(
        raw.target
            .as_ref()
            .and_then(|t| t.web_url.clone())
            .unwrap_or_else(|| raw.project.web_url.clone()),
    );
    item.occurred_at = raw.created_at;
    item.source_unread = true; // todos are the open set; done ones vanish
    item.attention = action_is_attention(&raw.action_name);
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(action: &str, target_title: Option<&str>) -> RawTodo {
        RawTodo {
            id: 1,
            project: TodoProject {
                name: "platform / api".into(),
                web_url: "https://gitlab.acme.io/platform/api".into(),
            },
            action_name: action.into(),
            author: TodoAuthor {
                name: "Priya Nair".into(),
            },
            target: target_title.map(|title| TodoTarget {
                iid: Some(482),
                title: Some(title.into()),
                web_url: Some("https://gitlab.acme.io/platform/api/-/merge_requests/482".into()),
            }),
            created_at: "2026-12-19T02:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn maps_review_request() {
        let item = map_todo(
            "gitlab-work",
            &todo("review_requested", Some("feat: token-bucket limiter")),
        );
        assert_eq!(item.kind, EventKind::Review);
        assert!(item.attention);
        assert!(item.source_unread);
        assert_eq!(item.actor, "Priya Nair");
        assert_eq!(item.title, "feat: token-bucket limiter");
        assert_eq!(
            item.url.as_deref(),
            Some("https://gitlab.acme.io/platform/api/-/merge_requests/482")
        );
    }

    #[test]
    fn maps_actions_to_kinds() {
        let cases = [
            ("mentioned", EventKind::Mention, true),
            ("directly_addressed", EventKind::Mention, true),
            ("review_requested", EventKind::Review, true),
            ("approval_required", EventKind::Review, true),
            ("build_failed", EventKind::Ci, false),
            ("marked", EventKind::Message, false),
            ("assigned", EventKind::Message, true),
        ];
        for (action, kind, attention) in cases {
            let item = map_todo("gl", &todo(action, None));
            assert_eq!(item.kind, kind, "{action}");
            assert_eq!(item.attention, attention, "{action}");
        }
    }

    #[test]
    fn todo_without_target_falls_back_to_project() {
        let item = map_todo("gl", &todo("marked", None));
        assert_eq!(item.title, "platform / api needs attention");
        assert_eq!(
            item.url.as_deref(),
            Some("https://gitlab.acme.io/platform/api")
        );
    }

    #[test]
    fn options_default_and_self_managed() {
        assert_eq!(
            GitLabOptions::default().api_base(),
            "https://gitlab.com/api/v4"
        );
        let self_managed = GitLabOptions {
            base_url: "https://gitlab.acme.io/".into(),
            poll_secs: 30,
            page_size: 25,
        };
        assert_eq!(self_managed.api_base(), "https://gitlab.acme.io/api/v4");
    }
}
