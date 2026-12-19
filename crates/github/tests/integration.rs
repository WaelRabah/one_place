//! GitHub plugin integration: a fake `/notifications` server on localhost
//! drives the plugin end-to-end through the real SDK contract and the
//! host ingestor — auth prompt, paged snapshot, etag 304 short-circuit,
//! and refresh all exercise the actual wire shape.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_github::GithubPlugin;
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::item::Item;
use one_place_sdk::{AuthAnswer, ControlMsg, PluginOutput, SourcePlugin};

struct FakeGitHub {
    listener: TcpListener,
    hits: Arc<AtomicUsize>,
    page_size: usize,
}

impl FakeGitHub {
    fn spawn(page_size: usize) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self {
            listener,
            hits: Arc::new(AtomicUsize::new(0)),
            page_size,
        });
        let task_server = Arc::clone(&server);
        std::thread::spawn(move || task_server.serve());
        server
    }

    fn base_url(&self) -> String {
        let addr = self.listener.local_addr().unwrap();
        format!("http://{addr}")
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn serve(&self) {
        for stream in self.listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            self.hits.fetch_add(1, Ordering::SeqCst);

            let first_line = request.lines().next().unwrap_or_default().to_owned();
            let conditional = request
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("if-none-match:"));
            let has_token = request.lines().any(|l| {
                l.to_ascii_lowercase()
                    .starts_with("authorization: bearer test-pat")
            });
            // `&page=N` (not `per_page=`!) is the pager.
            let page = first_line
                .split("&page=")
                .nth(1)
                .and_then(|rest| rest.split(['&', ' ']).next())
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(1);
            eprintln!("[fake-github] {first_line}");

            let (status, body) = self.respond(conditional, has_token, page);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nETag: \"etag-42\"\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }

    fn respond(&self, conditional: bool, has_token: bool, page: usize) -> (&'static str, String) {
        if !has_token {
            return ("401 Unauthorized", "{}".into());
        }
        if conditional {
            return ("304 Not Modified", String::new());
        }
        // Page 1: a full page; page 2: a short page (ends pagination).
        let count = if page == 1 { self.page_size } else { 1 };
        let notifications: Vec<serde_json::Value> = (0..count)
            .map(|i| {
                let id = (page - 1) * self.page_size + i + 1;
                serde_json::json!({
                    "id": format!("nt-{id}"),
                    "unread": id.is_multiple_of(2),
                    "reason": if i == 0 { "review_requested" } else { "subscribed" },
                    "updated_at": format!("2026-12-19T02:{:02}:{:02}Z", i % 60, id % 60),
                    "subject": {
                        "title": format!("Item {id}"),
                        "url": format!("https://api.github.com/repos/acme/platform/pulls/{id}"),
                        "type": "PullRequest"
                    },
                    "repository": {
                        "full_name": "acme/platform",
                        "html_url": "https://github.com/acme/platform"
                    }
                })
            })
            .collect();
        ("200 OK", serde_json::to_string(&notifications).unwrap())
    }
}

fn notif_item(instance: &str, native: &str) -> Item {
    // helper: count only — actual items come from the plugin.
    Item::new(
        one_place_sdk::item::ItemKey::new(instance, native),
        one_place_sdk::item::EventKind::Review,
    )
}

#[tokio::test]
async fn auth_snapshot_etag_and_refresh_lifecycle() {
    let server = FakeGitHub::spawn(3);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let mut options = serde_json::Map::new();
    options.insert("base_url".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    options.insert("page_size".into(), 3u32.into());
    let ctx = PluginContext {
        instance: "github-work".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(
            Arc::new(one_place_sdk::InMemorySecretStore::default()),
            "github-work",
        ),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor: Default::default(),
    };

    let plugin = Arc::new(GithubPlugin);
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // 1. Auth prompt surfaces (a Syncing status may arrive first).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no auth prompt");
        let output = out_rx.recv().await.expect("channel open");
        match output {
            PluginOutput::Auth { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected output: {other:?}"),
        }
    }
    control_tx
        .send(ControlMsg::AuthAnswer(AuthAnswer::Secret(
            "test-pat".into(),
        )))
        .await
        .unwrap();

    // 2. Snapshot: two pages (3 + 1 items), then SnapshotDone.
    let mut snapshot_batches = 0;
    let snapshot_id = loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "initial run stages a snapshot");
                snapshot_batches += 1;
                let report = ingestor.handle(PluginOutput::Batch(batch)).unwrap();
                assert!(report.changed > 0);
            }
            PluginOutput::SnapshotDone { snapshot_id, .. } => break snapshot_id,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected output: {other:?}"),
        }
    };
    assert_eq!(snapshot_batches, 2, "page 1 (full) + page 2 (short)");
    assert_eq!(snapshot_id.chars().filter(|c| *c == '-').count(), 4, "uuid");

    // 3. Read the read model: 4 items mapped and stored.
    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 4);
    assert!(
        rows.iter().any(|r| r.attention),
        "review_requested mapped to attention"
    );
    let unread = rows.iter().filter(|r| r.source_unread).count();
    assert_eq!(unread, 2, "unread flag round-trips");
    let _ = notif_item("github-work", "x");

    // Wait for the healthy status.
    let healthy = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
        .await
        .expect("status")
        .expect("channel open");
    assert!(matches!(
        healthy,
        PluginOutput::Status { status, .. } if status.state == one_place_sdk::SyncState::Healthy
    ));

    // 4. Refresh → server answers 304 (etag now persists) → no batches.
    let hits_before = server.hits();
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.hits() > hits_before, "refresh hit the server");

    // 5. Shutdown is graceful.
    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
