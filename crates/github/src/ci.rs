//! Config-gated CI enrichment for GitHub notifications.
//!
//! Notification threads for CheckSuites carry only a title ("X failed
//! for ..."). When a source sets `enrich_ci = true`, the plugin fetches
//! the commit's check runs (`GET .../commits/{sha}/check-runs`) and
//! appends a compact failure summary to the item body: which jobs
//! failed and conclude what. Off by default — it costs one extra API
//! request per CI notification.

use one_place_sdk::item::Item;
use one_place_sdk::EventKind;

use crate::model::GitHubOptions;

/// One element of `GET /repos/…/commits/{sha}/check-runs`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RawCheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct CheckRunsResponse {
    #[serde(default)]
    pub check_runs: Vec<RawCheckRun>,
}

/// Pure summary of check runs, for bodies and tests.
pub fn summarize_check_runs(runs: &[RawCheckRun]) -> Vec<String> {
    let mut lines = Vec::new();
    let failures: Vec<&RawCheckRun> = runs
        .iter()
        .filter(|run| {
            let conclusion = run.conclusion.as_deref().unwrap_or_default();
            matches!(conclusion, "failure" | "timed_out" | "cancelled")
        })
        .collect();
    let queued = runs
        .iter()
        .filter(|run| run.status == "queued" || run.status == "in_progress")
        .count();
    let other = runs.len().saturating_sub(failures.len() + queued);

    if runs.is_empty() {
        lines.push("No check runs reported.".into());
        return lines;
    }
    lines.push(format!(
        "**{}** of **{}** checks failed",
        failures.len(),
        runs.len()
    ));
    if !failures.is_empty() {
        let names: Vec<String> = failures
            .iter()
            .map(|run| match run.conclusion.as_deref() {
                Some("timed_out") => format!("`{}` (timed out)", run.name),
                Some("cancelled") => format!("`{}` (cancelled)", run.name),
                _ => format!("`{}`", run.name),
            })
            .collect();
        lines.push(format!("Failed: {}", names.join(", ")));
    }
    if queued > 0 {
        lines.push(format!("{queued} still running"));
    }
    if other > 0 && failures.is_empty() {
        lines.push(format!("{other} checks passed"));
    }
    lines
}

/// Fetch and rewrite the bodies of CI items. Best effort: transport
/// failures downgrade to a plain fallback body (the headline is better
/// than nothing), so the internal subject-url marker never leaks.
pub async fn enrich_ci_items(
    ctx: &one_place_sdk::auth::PluginContext,
    http: &reqwest::Client,
    token: &str,
    options: &GitHubOptions,
    items: &mut [Item],
) {
    for item in items.iter_mut().filter(|item| item.kind == EventKind::Ci) {
        let Some(subject_api_url) = subject_url_for_ci(item) else {
            continue;
        };
        let url = format!("{}_check-runs", subject_api_url.trim_end_matches('/'));
        let fetched = async {
            let response = http
                .get(&url)
                .bearer_auth(token)
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(format!("status {}", response.status()));
            }
            let parsed: CheckRunsResponse = response.json().await.map_err(|e| e.to_string())?;
            Ok(parsed)
        }
        .await;
        let _ = options;
        let _ = ctx;
        match fetched {
            Ok(parsed) => {
                let summary = summarize_check_runs(&parsed.check_runs);
                item.body = one_place_sdk::item::Body::markdown(summary.join("\n\n"));
            }
            Err(error) => {
                tracing::warn!(error = %error, "ci enrichment failed");
                item.body = one_place_sdk::item::Body::plain("Check-run details unavailable.");
            }
        }
    }
}

/// The CI item stores its subject API url in `body` prefixed with the
/// resource marker so enrichment can rebuild the check-runs URL.
/// (Kept here rather than in the wire item: it is plugin-internal.)
pub fn subject_url_for_ci(item: &Item) -> Option<String> {
    let body = item.body.as_str();
    body.strip_prefix("subject-url:").map(str::to_owned)
}

pub fn mark_subject_url(item: &mut Item, subject_api_url: &str) {
    item.body = one_place_sdk::item::Body::plain(format!("subject-url:{subject_api_url}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, status: &str, conclusion: Option<&str>) -> RawCheckRun {
        RawCheckRun {
            name: name.into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
        }
    }

    #[test]
    fn summarizes_failures_and_running() {
        let runs = vec![
            run("build", "completed", Some("success")),
            run("integration", "completed", Some("failure")),
            run("e2e", "completed", Some("timed_out")),
            run("deploy", "in_progress", None),
        ];
        let summary = summarize_check_runs(&runs);
        assert_eq!(summary[0], "**2** of **4** checks failed");
        assert_eq!(summary[1], "Failed: `integration`, `e2e` (timed out)");
        assert_eq!(summary[2], "1 still running");
    }

    #[test]
    fn all_passing_and_empty() {
        let runs = vec![run("a", "completed", Some("success"))];
        let summary = summarize_check_runs(&runs);
        assert!(summary[1].contains("passed"));
        assert!(summarize_check_runs(&[])[0].contains("No check runs"));
    }

    #[test]
    fn subject_url_roundtrip_for_ci_items() {
        let mut item = Item::new(one_place_sdk::item::ItemKey::new("gh", "n"), EventKind::Ci);
        mark_subject_url(&mut item, "https://api.github.com/repos/a/b/commits/sha1");
        assert_eq!(
            subject_url_for_ci(&item).as_deref(),
            Some("https://api.github.com/repos/a/b/commits/sha1")
        );
        // The enrich URL is the subject url + /check-runs.
        let base = subject_url_for_ci(&item).unwrap();
        assert!(base.ends_with("/commits/sha1"));
    }
}
