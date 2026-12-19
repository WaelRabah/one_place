//! CI enrichment focused test: the config-gated `enrich_ci` pass
//! fetches check runs and writes the markdown summary into item bodies,
//! with a graceful fallback when the endpoint misbehaves.

use std::io::{Read, Write};
use std::net::TcpListener;

use one_place_github::ci::{enrich_ci_items, mark_subject_url};
use one_place_github::model::GitHubOptions;
use one_place_sdk::auth::PluginContext;
use one_place_sdk::item::{EventKind, Item};

const CHECK_RUNS_FIXTURE: &str = r#"{
    "total_count": 3,
    "check_runs": [
        { "name": "build",    "status": "completed",   "conclusion": "success" },
        { "name": "integration", "status": "completed", "conclusion": "failure" },
        { "name": "e2e",      "status": "in_progress", "conclusion": null }
    ]
}"#;

struct FakeChecks {
    addr: std::net::SocketAddr,
    #[allow(dead_code)]
    status_line: &'static str,
}

impl FakeChecks {
    fn spawn(status_line: &'static str, body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status_line;
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 1024];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let _ = &buf[..n];
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).ok();
            }
        });
        Self { addr, status_line }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn ci_item(subject_url: &str) -> Item {
    let mut item = Item::new(
        one_place_sdk::item::ItemKey::new("github-work", "ci-1"),
        EventKind::Ci,
    );
    mark_subject_url(&mut item, subject_url);
    item
}

#[tokio::test]
async fn enrichment_writes_check_run_summary() {
    let server = FakeChecks::spawn("200 OK", CHECK_RUNS_FIXTURE);
    let ctx = PluginContext::new("github-work");
    let options = GitHubOptions {
        enrich_ci: true,
        ..Default::default()
    };
    let mut items = vec![ci_item(&format!(
        "{}/repos/acme/platform/commits/sha",
        server.base_url()
    ))];

    enrich_ci_items(&ctx, &reqwest::Client::new(), "pat", &options, &mut items).await;

    let body = items[0].body.as_str();
    assert!(items[0].body.is_markdown(), "summary is markdown");
    assert!(body.contains("**1** of **3** checks failed"), "{body}");
    assert!(body.contains("`integration`"), "{body}");
    assert!(body.contains("1 still running"), "{body}");
    // The internal subject-url marker is gone.
    assert!(!body.contains("subject-url:"));
}

#[tokio::test]
async fn enrichment_falls_back_gracefully_on_errors() {
    let server = FakeChecks::spawn("500 Internal Server Error", "{\"oops\":true}");
    let ctx = PluginContext::new("github-work");
    let options = GitHubOptions {
        enrich_ci: true,
        ..Default::default()
    };
    let mut items = vec![ci_item(&format!(
        "{}/repos/acme/platform/commits/sha",
        server.base_url()
    ))];

    enrich_ci_items(&ctx, &reqwest::Client::new(), "pat", &options, &mut items).await;

    let body = items[0].body.as_str();
    assert_eq!(body, "Check-run details unavailable.");
    assert!(!body.contains("subject-url:"), "marker never leaks");
}
