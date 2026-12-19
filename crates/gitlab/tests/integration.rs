//! GitLab plugin integration: a fake `/api/v4/todos` server on
//! localhost drives the plugin end-to-end — PAT prompt, paged snapshot,
//! cursor with the newest todo id, refresh.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_gitlab::GitlabPlugin;
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::{AuthAnswer, ControlMsg, PluginOutput, SourcePlugin};

struct FakeGitLab {
    listener: TcpListener,
    hits: Arc<AtomicUsize>,
    page_size: usize,
}

impl FakeGitLab {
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
        format!("http://{}", self.listener.local_addr().unwrap())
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
            let has_token = request
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("private-token: gl-pat"));
            let page = first_line
                .split("&page=")
                .nth(1)
                .and_then(|rest| rest.split(['&', ' ']).next())
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(1);

            let (status, body) = self.respond(has_token, page);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }

    fn respond(&self, has_token: bool, page: usize) -> (&'static str, String) {
        if !has_token {
            return ("401 Unauthorized", "{}".into());
        }
        let count = if page == 1 { self.page_size } else { 1 };
        let todos: Vec<serde_json::Value> = (0..count)
            .map(|i| {
                let id = (page - 1) as i64 * self.page_size as i64 + i as i64 + 1;
                let action = if i == 0 {
                    "review_requested"
                } else {
                    "mentioned"
                };
                serde_json::json!({
                    "id": id,
                    "project": {
                        "name": "platform / api",
                        "web_url": "https://gitlab.acme.io/platform/api"
                    },
                    "action_name": action,
                    "author": { "name": format!("Author {i}") },
                    "target": {
                        "iid": 400 + id,
                        "title": format!("MR !{} — attention needed", 400 + id),
                        "web_url": format!(
                            "https://gitlab.acme.io/platform/api/-/merge_requests/{id}"
                        )
                    },
                    "created_at": format!("2026-12-19T02:{:02}:00Z", i)
                })
            })
            .collect();
        ("200 OK", serde_json::to_string(&todos).unwrap())
    }
}

#[tokio::test]
async fn pat_snapshot_cursor_and_refresh() {
    let server = FakeGitLab::spawn(2);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let mut options = serde_json::Map::new();
    options.insert("base_url".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    options.insert("page_size".into(), 2u32.into());
    let ctx = PluginContext {
        instance: "gitlab-work".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(
            Arc::new(one_place_sdk::InMemorySecretStore::default()),
            "gitlab-work",
        ),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor: Default::default(),
    };

    let plugin = Arc::new(GitlabPlugin);
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // 1. PAT prompt.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no auth prompt");
        match out_rx.recv().await.expect("channel open") {
            PluginOutput::Auth { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    control_tx
        .send(ControlMsg::AuthAnswer(AuthAnswer::Secret("gl-pat".into())))
        .await
        .unwrap();

    // 2. Snapshot: two pages (2 + 1), then Done with last_event_id.
    let mut batches = 0;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some());
                batches += 1;
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                snapshot_id: _,
                cursor,
                ..
            } => {
                // Newest todo id across pages 1 (ids 1,2) and 2 (id 3… but
                // page 2 holds one item with id 3): cursor 3.
                assert_eq!(cursor.unwrap().get_i64("last_event_id"), Some(3));
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert_eq!(batches, 2);

    // 3. Read model holds the mapped todos.
    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|r| r.attention));
    assert!(rows.iter().all(|r| r.source_unread));

    // 4. Refresh re-lists (server counts hits).
    let hits = server.hits();
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.hits() > hits);

    // 5. Graceful shutdown.
    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
