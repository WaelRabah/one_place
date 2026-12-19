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
    /// Class name of the todo's target (`MergeRequest`, `Issue`,
    /// `Commit`, …). Drives where a description read goes; anything
    /// other than MR/issue degrades to the plain summary — there is
    /// deliberately no code browsing here.
    #[serde(default)]
    pub target_type: Option<String>,
    #[serde(default)]
    pub target: Option<TodoTarget>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TodoProject {
    #[serde(default)]
    pub id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub path_with_namespace: Option<String>,
    #[serde(default)]
    pub web_url: Option<String>,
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
    /// Present on real GitLab payloads (the docs example carries it);
    /// used as the fallback when the per-target description read fails.
    #[serde(default)]
    pub description: Option<String>,
    /// Last-change timestamp of the target MR/issue. Fingerprint for
    /// the cross-poll description cache: an unchanged value means the
    /// cached description is still fresh and the per-target read can
    /// be skipped entirely.
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
}

/// The `description` field of a single merge-request or issue read
/// (`GET /projects/:id/merge_requests/:iid` / `.../issues/:iid`).
#[derive(Debug, Clone, Deserialize)]
pub struct TargetDescription {
    #[serde(default)]
    pub description: Option<String>,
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
    /// Safety budget for one snapshot's paging: pages are fetched and
    /// validated before anything is emitted, and a listing that needs
    /// more than this many pages fails the run without committing
    /// anything (an incomplete snapshot would otherwise delete live
    /// todos beyond the cut). Default 20 pages (1000 todos at the
    /// default page size), clamped to 1..=1000.
    #[serde(default = "default_max_pages")]
    pub max_pages: u32,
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

fn default_max_pages() -> u32 {
    20
}

impl Default for GitLabOptions {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            poll_secs: default_poll_secs(),
            page_size: default_page_size(),
            max_pages: default_max_pages(),
        }
    }
}

impl GitLabOptions {
    pub fn api_base(&self) -> String {
        format!("{}/api/v4", self.base_url.trim_end_matches('/'))
    }

    /// The effective page budget: the configured `max_pages` clamped
    /// to 1..=1000 (0 would fail every run; unbounded paging on a
    /// pathological listing must stay bounded).
    pub fn max_pages(&self) -> u32 {
        self.max_pages.clamp(1, 1000)
    }
}

/// Human-readable action verb for the body summary.
fn action_label(action: &str) -> &str {
    match action {
        "mentioned" => "mentioned you",
        "directly_addressed" => "addressed you directly",
        "review_requested" => "requested your review",
        "assigned" => "assigned to you",
        "approval_required" => "needs your approval",
        "build_failed" => "build failed",
        "marked" => "marked for you",
        other => other,
    }
}

/// Does this todo's target have a readable description we may fetch?
/// Only merge requests and issues — the owner scope is issues + MRs,
/// no code browsing.
pub fn is_describable(raw: &RawTodo) -> bool {
    matches!(raw.target_type.as_deref(), Some("MergeRequest" | "Issue"))
        && raw.project.id.is_some()
        && raw.target.as_ref().and_then(|t| t.iid).is_some()
}

/// The nested API segment a description read targets (`merge_requests`
/// or `issues`); `None` for every other target type.
fn target_segment(raw: &RawTodo) -> Option<&'static str> {
    match raw.target_type.as_deref() {
        Some("MergeRequest") => Some("merge_requests"),
        Some("Issue") => Some("issues"),
        _ => None,
    }
}

/// The enumerable path to one todo's target description read:
/// `/projects/:id/merge_requests/:iid` (or `issues`). `None` when the
/// todo lacks the ids the read needs.
pub fn target_description_path(raw: &RawTodo) -> Option<String> {
    let segment = target_segment(raw)?;
    let project_id = raw.project.id?;
    let iid = raw.target.as_ref().and_then(|t| t.iid)?;
    Some(format!("/projects/{project_id}/{segment}/{iid}"))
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

/// Map one raw todo to the normalized item. The body's description is
/// the summary only — `map_todo_with_description` is the enriched path.
pub fn map_todo(instance: &str, raw: &RawTodo) -> Item {
    map_todo_with_description(instance, raw, None)
}

/// Map one raw todo to the normalized item, folding in a freshly read
/// target description when one was fetched. A `None` description (or an
/// empty one) degrades to the embedded `target.description`, then to
/// the bare summary — description reads must never fail a sync.
pub fn map_todo_with_description(instance: &str, raw: &RawTodo, description: Option<&str>) -> Item {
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
    item.body = one_place_sdk::item::Body::markdown(todo_body(raw, description));
    item.url = raw
        .target
        .as_ref()
        .and_then(|t| t.web_url.clone())
        .or_else(|| raw.project.web_url.clone());
    item.occurred_at = raw.created_at;
    item.source_unread = true; // todos are the open set; done ones vanish
    item.attention = action_is_attention(&raw.action_name);
    item
}

/// The readable reader body: who/what, the project, the MR-or-issue
/// reference, labels/state, the deep link, then the description text
/// (fetched fresh, else the payload's embedded copy) when non-empty.
fn todo_body(raw: &RawTodo, description: Option<&str>) -> String {
    let mut lines: Vec<String> = vec![format!(
        "{} · **{}** in **{}**",
        raw.author.name,
        action_label(&raw.action_name),
        raw.project.name
    )];
    if let Some((reference, title)) = target_reference(raw) {
        let mut line = format!("**{reference}**");
        if let Some(title) = title {
            line.push_str(&format!(" — {title}"));
        }
        lines.push(line);
    }
    if let Some(target) = &raw.target {
        let mut meta: Vec<String> = Vec::new();
        if let Some(state) = &target.state {
            if !state.is_empty() {
                meta.push(state.clone());
            }
        }
        if !target.labels.is_empty() {
            meta.push(target.labels.join(", "));
        }
        if !meta.is_empty() {
            lines.push(meta.join(" · "));
        }
    }
    if let Some(url) = raw
        .target
        .as_ref()
        .and_then(|t| t.web_url.as_deref())
        .or(raw.project.web_url.as_deref())
    {
        lines.push(format!("[Open in GitLab]({url})"));
    }

    let text = description
        .filter(|d| !d.trim().is_empty())
        .or_else(|| raw.target.as_ref().and_then(|t| t.description.as_deref()))
        .map(str::trim)
        .filter(|d| !d.is_empty());
    if let Some(text) = text {
        lines.push(format!("---\n\n{text}"));
    }
    lines.join("\n\n")
}

/// The `!iid` / `#iid` reference (and title) naming a todo's target,
/// e.g. `!482` for merge requests, `#12` for issues.
fn target_reference(raw: &RawTodo) -> Option<(String, Option<String>)> {
    let target = raw.target.as_ref()?;
    let iid = target.iid?;
    let prefix = match raw.target_type.as_deref() {
        Some("MergeRequest") => "!",
        Some("Issue") => "#",
        _ => return None,
    };
    Some((format!("{prefix}{iid}"), target.title.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo(action: &str, target_title: Option<&str>) -> RawTodo {
        RawTodo {
            id: 1,
            project: TodoProject {
                id: Some(7),
                name: "platform / api".into(),
                path_with_namespace: Some("platform/api".into()),
                web_url: Some("https://gitlab.acme.io/platform/api".into()),
            },
            action_name: action.into(),
            author: TodoAuthor {
                name: "Priya Nair".into(),
            },
            target_type: target_title.map(|_| "MergeRequest".into()),
            target: target_title.map(|title| TodoTarget {
                iid: Some(482),
                title: Some(title.into()),
                web_url: Some("https://gitlab.acme.io/platform/api/-/merge_requests/482".into()),
                description: None,
                updated_at: Some("2026-12-19T02:00:00Z".into()),
                state: Some("opened".into()),
                labels: vec!["backend".into(), "urgent".into()],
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
    fn body_carries_summary_reference_and_link_without_description() {
        let item = map_todo(
            "gl",
            &todo("review_requested", Some("feat: token-bucket limiter")),
        );
        assert!(item.body.is_markdown());
        let body = item.body.as_str();
        assert!(
            body.contains("Priya Nair · **requested your review** in **platform / api**"),
            "{body}"
        );
        assert!(body.contains("**!482**"), "{body}");
        assert!(body.contains("feat: token-bucket limiter"), "{body}");
        assert!(body.contains("backend, urgent"), "{body}");
        assert!(
            body.contains(
                "[Open in GitLab](https://gitlab.acme.io/platform/api/-/merge_requests/482)"
            ),
            "{body}"
        );
        assert!(!body.contains("bump the version"), "{body}");
    }

    #[test]
    fn fetched_description_wins_and_embeds_below_the_summary() {
        let item = map_todo_with_description(
            "gl",
            &todo("review_requested", Some("feat: token-bucket limiter")),
            Some("Adds a token-bucket limiter. Bump the version too."),
        );
        let body = item.body.as_str();
        let split = body.find("---").expect("description divider");
        assert!(
            body[..split].contains("Priya Nair · **requested your review** in **platform / api**"),
            "{body}"
        );
        assert!(
            body[split..].contains("Adds a token-bucket limiter."),
            "{body}"
        );
    }

    #[test]
    fn embedded_target_description_is_the_fallback() {
        let mut raw = todo("mentioned", Some("fix the flap"));
        raw.target.as_mut().unwrap().description =
            Some("Embedded body from the todos payload.".into());
        for fetched in [None, Some(""), Some("   ")] {
            let item = map_todo_with_description("gl", &raw, fetched);
            assert!(
                item.body
                    .as_str()
                    .contains("Embedded body from the todos payload."),
                "fetched={fetched:?}: {}",
                item.body.as_str()
            );
            assert!(item.body.as_str().contains("#482") || item.body.as_str().contains("!482"));
        }
    }

    #[test]
    fn description_path_covers_mr_and_issue_only() {
        let mr = todo("review_requested", Some("x"));
        assert!(is_describable(&mr));
        assert_eq!(
            target_description_path(&mr).as_deref(),
            Some("/projects/7/merge_requests/482")
        );

        let mut issue = todo("assigned", None);
        issue.target_type = Some("Issue".into());
        issue.target = Some(TodoTarget {
            iid: Some(12),
            title: Some("login flakes".into()),
            web_url: Some("https://gitlab.acme.io/platform/api/-/issues/12".into()),
            description: None,
            updated_at: None,
            state: Some("opened".into()),
            labels: vec![],
        });
        assert!(is_describable(&issue));
        assert_eq!(
            target_description_path(&issue).as_deref(),
            Some("/projects/7/issues/12")
        );
        assert!(map_todo("gl", &issue).body.as_str().contains("**#12**"));

        // Other target types (Commit, …) never fetch — no code browsing.
        let mut commit = todo("marked", Some("deadbeef"));
        commit.target_type = Some("Commit".into());
        assert!(!is_describable(&commit));
        assert_eq!(target_description_path(&commit), None);

        // Missing ids can't build a path either.
        let mut no_iid = todo("review_requested", Some("x"));
        no_iid.target.as_mut().unwrap().iid = None;
        assert!(!is_describable(&no_iid));
        assert_eq!(target_description_path(&no_iid), None);
    }

    #[test]
    fn todos_payload_parses_real_shape() {
        // The shape from the official docs example, trimmed.
        let raw: RawTodo = serde_json::from_value(serde_json::json!({
            "id": 102,
            "project": {
                "id": 2,
                "name": "Gitlab Ce",
                "name_with_namespace": "Gitlab Org / Gitlab Ce",
                "path": "gitlab-foss",
                "path_with_namespace": "gitlab-org/gitlab-foss",
                "web_url": "https://gitlab.example.com/gitlab-org/gitlab-foss"
            },
            "author": { "name": "Administrator", "username": "root", "id": 1 },
            "action_name": "marked",
            "target_type": "MergeRequest",
            "target": {
                "id": 34,
                "iid": 7,
                "project_id": 2,
                "title": "Add the thing",
                "description": "Et ea et omnis illum.",
                "state": "opened",
                "labels": ["enhancement"]
            },
            "target_url": "https://gitlab.example.com/gitlab-org/gitlab-foss/-/merge_requests/7",
            "body": "Add the thing",
            "state": "pending",
            "created_at": "2016-06-17T07:52:35.225Z",
            "updated_at": "2016-06-17T07:52:35.225Z"
        }))
        .unwrap();
        let item = map_todo("gl", &raw);
        assert_eq!(item.title, "Add the thing");
        assert!(item.body.as_str().contains("**!7**"));
        assert!(item.body.as_str().contains("Et ea et omnis illum."));
        assert_eq!(
            target_description_path(&raw).as_deref(),
            Some("/projects/2/merge_requests/7")
        );
    }

    #[test]
    fn options_default_and_self_managed() {
        assert_eq!(
            GitLabOptions::default().api_base(),
            "https://gitlab.com/api/v4"
        );
        assert_eq!(GitLabOptions::default().max_pages(), 20);

        let self_managed = GitLabOptions {
            base_url: "https://gitlab.acme.io/".into(),
            poll_secs: 30,
            page_size: 25,
            max_pages: 5,
        };
        assert_eq!(self_managed.api_base(), "https://gitlab.acme.io/api/v4");
        assert_eq!(self_managed.max_pages(), 5);
    }

    #[test]
    fn options_max_pages_clamps_and_deserializes_with_default() {
        // Absent key -> serde default (20 pages).
        let absent: GitLabOptions =
            serde_json::from_value(serde_json::json!({ "poll_secs": 30 })).unwrap();
        assert_eq!(absent.max_pages(), 20);

        // Out-of-range values clamp to 1..=1000.
        for (configured, expected) in [(0u32, 1u32), (1, 1), (1000, 1000), (1001, 1000)] {
            let opts = GitLabOptions {
                max_pages: configured,
                ..Default::default()
            };
            assert_eq!(opts.max_pages(), expected, "configured={configured}");
        }
    }
}
