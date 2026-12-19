//! The swap proof (plan step 11): two instances seeded with real
//! plugins against local fake provider APIs — `gitlab-work` on the
//! GitLab plugin, `github-work` on the GitHub plugin. Flipping the
//! config disables one and enables the other without an app restart,
//! and the same `page_query`/`counts` shape returns populated (non-
//! empty) results against each. The disabled instance keeps its
//! items; only its task and health change.
//!
//! This is the "replace GitLab with GitHub by flipping a setting"
//! promise, proven end-to-end through the supervisor.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use one_place_core::app_service::AppService;
use one_place_core::config::{Config, SourceConfig};
use one_place_core::store::{PageQuery, Store};
use one_place_core::supervisor::Supervisor;
use one_place_github::GithubPlugin;
use one_place_gitlab::GitlabPlugin;
use one_place_sdk::{EventKind, SyncState};

/// A minimal static JSON API on localhost: one page, two items,
/// whichever auth header arrives it records it and answers a canned
/// body depending on `flavor` ("github" or "gitlab").
struct FakeApi {
    listener: TcpListener,
}

impl FakeApi {
    fn spawn(flavor: &'static str) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Arc::new(Self { listener });
        let api_task = Arc::clone(&api);
        std::thread::spawn(move || api_task.serve(flavor));
        api
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    fn serve(&self, flavor: &str) {
        for stream in self.listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let authorized = match flavor {
                "github" => request.lines().any(|l| {
                    l.to_ascii_lowercase()
                        .starts_with("authorization: bearer pat-")
                }),
                _ => request
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("private-token: pat-")),
            };
            let (status, body) = if authorized {
                match flavor {
                    "github" => (
                        "200 OK",
                        r#"[
                            {
                                "id": "gh-1",
                                "unread": true,
                                "reason": "review_requested",
                                "updated_at": "2026-12-19T01:00:00Z",
                                "subject": {
                                    "title": "review the rate limiter",
                                    "url": "https://api.github.com/repos/acme/platform/pulls/9",
                                    "type": "PullRequest"
                                },
                                "repository": {
                                    "full_name": "acme/platform",
                                    "html_url": "https://github.com/acme/platform"
                                }
                            },
                            {
                                "id": "gh-2",
                                "unread": false,
                                "reason": "subscribed",
                                "updated_at": "2026-12-19T01:30:00Z",
                                "subject": {
                                    "title": "release v2.4",
                                    "url": "https://api.github.com/repos/acme/platform/releases/v2.4",
                                    "type": "Release"
                                },
                                "repository": {
                                    "full_name": "acme/platform",
                                    "html_url": "https://github.com/acme/platform"
                                }
                            }
                        ]"#,
                    ),
                    _ => (
                        "200 OK",
                        r#"[
                            {
                                "id": 101,
                                "project": {
                                    "name": "platform / api",
                                    "web_url": "https://gitlab.acme.io/platform/api"
                                },
                                "action_name": "review_requested",
                                "author": { "name": "Dana" },
                                "target": {
                                    "iid": 412,
                                    "title": "MR !412 needs your review",
                                    "web_url": "https://gitlab.acme.io/platform/api/-/merge_requests/412"
                                },
                                "created_at": "2026-12-19T01:00:00Z"
                            },
                            {
                                "id": 102,
                                "project": {
                                    "name": "platform / web",
                                    "web_url": "https://gitlab.acme.io/platform/web"
                                },
                                "action_name": "mentioned",
                                "author": { "name": "Priya" },
                                "target": {
                                    "iid": 61,
                                    "title": "Discussion about the pane transitions",
                                    "web_url": "https://gitlab.acme.io/platform/web/-/issues/61"
                                },
                                "created_at": "2026-12-19T01:20:00Z"
                            }
                        ]"#,
                    ),
                }
            } else {
                ("401 Unauthorized", "[]")
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nETag: \"swap\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }
}

fn source_config(plugin: &str, enabled: bool, base_url: &str) -> SourceConfig {
    let mut options = toml::Table::new();
    options.insert("base_url".into(), base_url.into());
    options.insert("poll_secs".into(), toml::Value::Integer(3600));
    SourceConfig {
        plugin: plugin.into(),
        enabled,
        options,
    }
}

async fn wait_for_instance(
    app: &AppService,
    instance: &str,
    expect_unread: u64,
) -> (u64, Vec<one_place_core::store::ItemRow>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out seeding {instance}"
        );
        let counts = app.counts(Some(instance), &None).unwrap();
        let rows = app
            .page(&PageQuery {
                instance: Some(instance.to_owned()),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        if counts.total == 2 {
            // Same shape both providers: 2 items, attention present,
            // review-kind present.
            assert_eq!(counts.unread, expect_unread);
            assert!(rows.iter().any(|r| r.attention), "{instance}: attention");
            assert!(
                rows.iter().any(|r| r.kind == EventKind::Review),
                "{instance}: review kind"
            );
            assert!(!rows.is_empty());
            return (counts.total, rows);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn gitlab_github_swap_via_config_without_restart() {
    let gitlab_api = FakeApi::spawn("gitlab");
    let github_api = FakeApi::spawn("github");

    // One host, one supervisor, tokens preloaded in an in-memory store —
    // both plugins point at their local fake provider.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let (app, ingestor) = AppService::with_ingestor(Arc::new(store));
    let app = Arc::new(app);

    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("gitlab-work", "token", "pat-gl").unwrap();
    secrets.set("github-work", "token", "pat-gh").unwrap();

    let store = app.store().clone();
    let supervisor = Supervisor::new(Arc::clone(&store), Arc::clone(&app), Arc::new(ingestor))
        .with_secret_store(secrets);
    supervisor.register("gitlab", Arc::new(|| Arc::new(GitlabPlugin)));
    supervisor.register("github", Arc::new(|| Arc::new(GithubPlugin)));
    let supervisor = Arc::new(supervisor);

    // Config A: GitLab on, GitHub off.
    let mut config_a = Config::default();
    config_a.sources.insert(
        "gitlab-work".to_owned(),
        source_config("gitlab", true, &gitlab_api.base_url()),
    );
    config_a.sources.insert(
        "github-work".to_owned(),
        source_config("github", false, &github_api.base_url()),
    );
    supervisor.apply_config(&config_a).await;

    let (gl_total, gl_rows) = wait_for_instance(&app, "gitlab-work", 2).await;
    assert_eq!(gl_total, 2);
    assert_eq!(gl_rows[0].instance, "gitlab-work");
    // GitHub never ran.
    assert_eq!(app.counts(Some("github-work"), &None).unwrap().total, 0);
    assert_eq!(
        app.source_health()
            .unwrap()
            .iter()
            .find(|(i, _, _)| i == "github-work")
            .map(|(_, _, s)| *s),
        Some(SyncState::Disabled)
    );

    // Config B: the swap — same file, different flag. No app restart,
    // no new process; the supervisor reconciles.
    let mut config_b = config_a.clone();
    config_b.sources.get_mut("gitlab-work").unwrap().enabled = false;
    config_b.sources.get_mut("github-work").unwrap().enabled = true;
    supervisor.apply_config(&config_b).await;

    // GitHub now populates through the same query shapes.
    let (gh_total, gh_rows) = wait_for_instance(&app, "github-work", 1).await;
    assert_eq!(gh_total, 2);
    assert_eq!(gh_rows[0].instance, "github-work");

    // GitLab's task is gone, health disabled, but its items remain —
    // the read model keeps history, the inbox just stops syncing.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let health = app.source_health().unwrap();
        let gl = health
            .iter()
            .find(|(i, _, _)| i == "gitlab-work")
            .map(|(_, _, s)| *s);
        if gl == Some(SyncState::Disabled) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "gitlab never disabled"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let gl_after = app
        .page(&PageQuery {
            instance: Some("gitlab-work".to_owned()),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(gl_after.len(), 2, "disabled instance keeps its items");
    assert_eq!(app.counts(Some("gitlab-work"), &None).unwrap().unread, 2);

    // And back again (round trip).
    supervisor.apply_config(&config_a).await;
    wait_for_instance(&app, "gitlab-work", 2).await;

    supervisor.shutdown_all().await;
}
