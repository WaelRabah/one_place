//! Wire types for the GitHub Notifications API and their mapping into the
//! normalized `Item` vocabulary.

use chrono::{DateTime, Utc};
use one_place_sdk::item::{EventKind, Item, ItemKey};
use serde::Deserialize;

/// One element of `GET /notifications`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawNotification {
    pub id: String,
    pub unread: bool,
    pub reason: String,
    pub updated_at: DateTime<Utc>,
    pub subject: Subject,
    pub repository: Repository,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Subject {
    pub title: String,
    pub url: String,
    #[serde(rename = "type")]
    pub subject_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Repository {
    pub full_name: String,
    pub html_url: String,
}

/// Does this reason mean "needs you"?
fn reason_is_attention(reason: &str) -> bool {
    matches!(
        reason,
        "mention" | "team_mention" | "review_requested" | "assign" | "invitation"
    )
}

/// Which normalized kind is this notification?
fn kind_of(reason: &str, subject_type: &str) -> EventKind {
    if matches!(reason, "mention" | "team_mention") {
        return EventKind::Mention;
    }
    if reason == "ci_activity" || subject_type.eq_ignore_ascii_case("CheckSuite") {
        return EventKind::Ci;
    }
    if subject_type.eq_ignore_ascii_case("PullRequest") {
        return EventKind::Review;
    }
    EventKind::Message
}

/// Map a subject API url (`.../repos/o/r/pulls/12`) to a browsable page
/// (`https://github.com/o/r/pull/12`). Best effort: unknown shapes fall
/// back to the repository page.
fn html_url(subject_api_url: &str, repo_html_url: &str) -> String {
    // Split after "/repos/<owner>/<repo>"; the remainder is the resource
    // path we rebase onto the repository's html url.
    let marker = "/repos/";
    let Some(pos) = subject_api_url.find(marker) else {
        return repo_html_url.to_owned();
    };
    let after = &subject_api_url[pos + marker.len()..];
    // after = "owner/repo/pulls/12"
    let mut parts = after.splitn(3, '/');
    let _owner = parts.next();
    let _repo = parts.next();
    let remainder = parts.next().unwrap_or("");
    let (tail, suffix) = match remainder.split_once('/') {
        Some((resource, number)) => (resource, number),
        None => ("", ""),
    };
    let browsable = match tail {
        "pulls" => format!("pull/{suffix}"),
        "issues" => format!("issues/{suffix}"),
        "commits" => format!("commit/{suffix}"),
        "releases" => format!("releases/tag/{suffix}"),
        _ => return repo_html_url.to_owned(),
    };
    format!("{repo_html_url}/{browsable}")
}

/// A plugin's typed `[sources.X]` options.
#[derive(Debug, Clone, Deserialize)]
pub struct GitHubOptions {
    /// GitHub Enterprise Server base, e.g. `https://ghe.acme.io` (the
    /// plugin appends `/api/v3`). Default: github.com.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Poll cadence in seconds; default 60 (GitHub's guidance minimum).
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
    /// Page size for notification listing; default 50, max 100.
    #[serde(default = "default_page_size")]
    pub page_size: u32,
    /// Fetch check-run failure details for CI notifications
    /// (one extra request per CI item). Default off.
    #[serde(default)]
    pub enrich_ci: bool,
}

fn default_poll_secs() -> u64 {
    60
}

fn default_page_size() -> u32 {
    50
}

impl Default for GitHubOptions {
    fn default() -> Self {
        Self {
            base_url: None,
            poll_secs: default_poll_secs(),
            page_size: default_page_size(),
            enrich_ci: false,
        }
    }
}

impl GitHubOptions {
    pub fn api_base(&self) -> String {
        match &self.base_url {
            Some(base) => format!("{}/api/v3", base.trim_end_matches('/')),
            None => "https://api.github.com".to_owned(),
        }
    }
}

/// Map one raw notification to the normalized item. When `enrich_ci` is
/// on, CI items carry their subject URL inside the body as a marker for
/// the enrichment pass (which replaces the body with the real summary).
pub fn map_notification(instance: &str, raw: &RawNotification, enrich_ci: bool) -> Item {
    let kind = kind_of(&raw.reason, &raw.subject.subject_type);
    let mut item = Item::new(ItemKey::new(instance, raw.id.clone()), kind);
    item.actor = raw.repository.full_name.clone();
    item.title = raw.subject.title.clone();
    item.body = one_place_sdk::item::Body::plain(format!(
        "Reason: `{}` · updated {}",
        raw.reason,
        raw.updated_at.to_rfc3339()
    ));
    item.url = Some(html_url(&raw.subject.url, &raw.repository.html_url));
    item.occurred_at = raw.updated_at;
    item.source_unread = raw.unread;
    item.attention = reason_is_attention(&raw.reason);
    if enrich_ci && item.kind == EventKind::Ci {
        item.body = one_place_sdk::item::Body::plain(format!("subject-url:{}", raw.subject.url));
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> RawNotification {
        serde_json::from_value(serde_json::json!({
            "id": "4219935901",
            "unread": true,
            "reason": "review_requested",
            "updated_at": "2026-12-19T02:00:00Z",
            "subject": {
                "title": "feat: token-bucket limiter",
                "url": "https://api.github.com/repos/acme/platform/pulls/482",
                "type": "PullRequest"
            },
            "repository": {
                "full_name": "acme/platform",
                "html_url": "https://github.com/acme/platform"
            }
        }))
        .unwrap()
    }

    #[allow(clippy::needless_borrows_for_generic_args)]
    fn map(raw: &RawNotification) -> Item {
        map_notification("github-work", raw, false)
    }

    #[test]
    fn maps_review_request_with_attention_and_html_url() {
        let item = map(&fixture());
        assert_eq!(item.kind, EventKind::Review);
        assert!(item.attention, "review_requested needs you");
        assert!(item.source_unread);
        assert_eq!(
            item.url.as_deref(),
            Some("https://github.com/acme/platform/pull/482")
        );
        assert_eq!(item.actor, "acme/platform");
        assert_eq!(item.title, "feat: token-bucket limiter");
    }

    #[test]
    fn maps_reasons_to_kinds_and_attention() {
        let cases = [
            ("mention", "Issue", EventKind::Mention, true),
            ("team_mention", "Issue", EventKind::Mention, true),
            ("assign", "Issue", EventKind::Message, true),
            ("ci_activity", "CheckSuite", EventKind::Ci, false),
            ("subscribed", "CheckSuite", EventKind::Ci, false),
            ("subscribed", "Issue", EventKind::Message, false),
        ];
        for (reason, subject_type, kind, attention) in cases {
            let raw = RawNotification {
                id: "1".into(),
                unread: false,
                reason: reason.into(),
                updated_at: Utc::now(),
                subject: Subject {
                    title: "t".into(),
                    url: "https://api.github.com/repos/acme/platform/issues/9".into(),
                    subject_type: subject_type.into(),
                },
                repository: Repository {
                    full_name: "acme/platform".into(),
                    html_url: "https://github.com/acme/platform".into(),
                },
            };
            let item = map_notification("gh", &raw, false);
            assert_eq!(item.kind, kind, "{reason}/{subject_type}");
            assert_eq!(item.attention, attention, "{reason}/{subject_type}");
        }
    }

    #[test]
    fn html_urls_cover_shapes() {
        let repo = "https://github.com/acme/platform";
        assert_eq!(
            html_url("https://api.github.com/repos/acme/platform/pulls/12", repo),
            "https://github.com/acme/platform/pull/12"
        );
        assert_eq!(
            html_url("https://api.github.com/repos/acme/platform/issues/13", repo),
            "https://github.com/acme/platform/issues/13"
        );
        assert_eq!(
            html_url(
                "https://api.github.com/repos/acme/platform/commits/abc123",
                repo
            ),
            "https://github.com/acme/platform/commit/abc123"
        );
        assert_eq!(
            html_url(
                "https://api.github.com/repos/acme/platform/releases/v1.2.3",
                repo
            ),
            "https://github.com/acme/platform/releases/tag/v1.2.3"
        );
        assert_eq!(html_url("https://elsewhere.example/x", repo), repo);
    }

    #[test]
    fn options_defaults_and_enterprise_base() {
        let gh = GitHubOptions::default();
        assert_eq!(gh.api_base(), "https://api.github.com");
        assert_eq!(gh.poll_secs, 60);
        let ghe = GitHubOptions {
            base_url: Some("https://ghe.acme.io/".into()),
            poll_secs: 30,
            page_size: 25,
            enrich_ci: true,
        };
        assert_eq!(ghe.api_base(), "https://ghe.acme.io/api/v3");
    }
}
