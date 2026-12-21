//! GitLab plugin integration: a fake `/api/v4` server on localhost
//! drives the plugin end-to-end — PAT prompt, paged snapshot, MR/issue
//! description reads, cursor with the newest todo id, steady-state
//! reconcile of done todos, refresh.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_gitlab::GitlabPlugin;
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::{AuthAnswer, ControlMsg, PluginOutput, SourcePlugin};

/// One scripted todo row the fake server hands out.
#[derive(Clone)]
struct TodoRow {
    id: i64,
    iid: i64,
    target_type: &'static str,
}

struct FakeGitLab {
    listener: TcpListener,
    hits: Arc<AtomicUsize>,
    page_size: usize,
    /// The open-todo set; tests mutate it between polls.
    todos: Arc<Mutex<Vec<TodoRow>>>,
    /// iid → description served by the per-target reads.
    descriptions: Arc<Mutex<HashMap<i64, String>>>,
    /// When set, the per-target read for this iid fails (500).
    failing_iid: Arc<Mutex<Option<i64>>>,
    /// Flip to drop todo 2 from the listing (marked done at GitLab).
    done_todo_2: Arc<AtomicBool>,
}

impl FakeGitLab {
    fn spawn(page_size: usize) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self {
            listener,
            hits: Arc::new(AtomicUsize::new(0)),
            page_size,
            todos: Arc::new(Mutex::new(Vec::new())),
            descriptions: Arc::new(Mutex::new(HashMap::new())),
            failing_iid: Arc::new(Mutex::new(None)),
            done_todo_2: Arc::new(AtomicBool::new(false)),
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

    fn set_todos(&self, todos: Vec<TodoRow>) {
        *self.todos.lock().unwrap() = todos;
    }

    fn set_description(&self, iid: i64, text: &str) {
        self.descriptions
            .lock()
            .unwrap()
            .insert(iid, text.to_owned());
    }

    fn fail_description_for(&self, iid: i64) {
        *self.failing_iid.lock().unwrap() = Some(iid);
    }

    fn mark_todo_2_done(&self) {
        self.done_todo_2.store(true, Ordering::SeqCst);
    }

    fn serve(&self) {
        for stream in self.listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 8192];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            self.hits.fetch_add(1, Ordering::SeqCst);
            let first_line = request.lines().next().unwrap_or_default().to_owned();
            let has_token = request
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("private-token: gl-pat"));

            let (status, body) = self.respond(&first_line, has_token);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }

    fn respond(&self, first_line: &str, has_token: bool) -> (&'static str, String) {
        if !has_token {
            return ("401 Unauthorized", "{}".into());
        }
        let path = first_line.split_whitespace().nth(1).unwrap_or_default();

        // Per-target description reads:
        //   /api/v4/projects/7/merge_requests/:iid  (or .../issues/:iid)
        for segment in ["merge_requests", "issues"] {
            if let Some(rest) = path.split(&format!("/projects/7/{segment}/")).nth(1) {
                let iid: i64 = rest
                    .split(['?', ' '])
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(-1);
                if *self.failing_iid.lock().unwrap() == Some(iid) {
                    return ("500 Internal Server Error", "{}".into());
                }
                let description = self
                    .descriptions
                    .lock()
                    .unwrap()
                    .get(&iid)
                    .cloned()
                    .unwrap_or_default();
                return (
                    "200 OK",
                    serde_json::json!({ "description": description }).to_string(),
                );
            }
        }

        if path.starts_with("/api/v4/todos") {
            let page = path
                .split("&page=")
                .nth(1)
                .and_then(|rest| rest.split(['&', ' ']).next())
                .and_then(|p| p.parse::<usize>().ok())
                .unwrap_or(1);
            return ("200 OK", self.todos_page(page));
        }

        ("404 Not Found", "{}".into())
    }

    fn todos_page(&self, page: usize) -> String {
        let open: Vec<TodoRow> = self
            .todos
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !(self.done_todo_2.load(Ordering::SeqCst) && t.id == 2))
            .cloned()
            .collect();
        let start = (page - 1).saturating_mul(self.page_size);
        let slice: &[TodoRow] = if start < open.len() {
            &open[start..(start + self.page_size).min(open.len())]
        } else {
            &[]
        };
        let todos: Vec<serde_json::Value> = slice
            .iter()
            .map(|t| {
                let action = if t.id == 1 {
                    "review_requested"
                } else {
                    "mentioned"
                };
                let kind_path = if t.target_type == "Issue" {
                    "issues"
                } else {
                    "merge_requests"
                };
                serde_json::json!({
                    "id": t.id,
                    "project": {
                        "id": 7,
                        "name": "platform / api",
                        "path_with_namespace": "platform/api",
                        "web_url": "https://gitlab.acme.io/platform/api"
                    },
                    "action_name": action,
                    "author": { "name": format!("Author {}", t.id) },
                    "target_type": t.target_type,
                    "target": {
                        "iid": t.iid,
                        "title": format!("Target !{} — attention needed", t.iid),
                        "web_url": format!(
                            "https://gitlab.acme.io/platform/api/-/{kind_path}/{}",
                            t.iid
                        ),
                        "state": "opened",
                        "labels": ["backend"]
                    },
                    "created_at": format!("2026-12-19T02:{:02}:00Z", t.id % 60)
                })
            })
            .collect();
        serde_json::to_string(&todos).unwrap()
    }
}

/// Drain outputs until the next `SnapshotDone`, applying batches to
/// the ingestor as they arrive. Returns the committed cursor.
async fn next_snapshot_done(
    out_rx: &mut tokio::sync::mpsc::Receiver<PluginOutput>,
    ingestor: &Ingestor,
) -> one_place_sdk::Cursor {
    loop {
        let output = tokio::time::timeout(Duration::from_secs(10), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                instance,
                snapshot_id,
                cursor,
            } => {
                // Apply the done (like the supervisor does): this is
                // what triggers the host-side reconcile + cursor commit.
                ingestor
                    .handle(PluginOutput::SnapshotDone {
                        instance,
                        snapshot_id,
                        cursor: cursor.clone(),
                    })
                    .unwrap();
                return cursor.expect("snapshot commits a cursor");
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
}

fn page_rows(ingestor: &Ingestor) -> Vec<one_place_core::store::ItemRow> {
    ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap()
}

#[tokio::test]
async fn pat_snapshot_cursor_and_refresh() {
    let server = FakeGitLab::spawn(2);
    server.set_todos(vec![
        TodoRow {
            id: 1,
            iid: 401,
            target_type: "MergeRequest",
        },
        TodoRow {
            id: 2,
            iid: 402,
            target_type: "MergeRequest",
        },
        TodoRow {
            id: 3,
            iid: 403,
            target_type: "Issue",
        },
    ]);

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

/// Spawn the plugin against `server` with an empty in-memory secret
/// store (PAT prompt answered by the caller), returning the control
/// sender, output receiver, ingestor and task handle.
async fn spawn_plugin(
    server: &FakeGitLab,
) -> (
    tokio::sync::mpsc::Sender<ControlMsg>,
    tokio::sync::mpsc::Receiver<PluginOutput>,
    Ingestor,
    tokio::task::JoinHandle<()>,
) {
    let dir = tempfile::tempdir().unwrap();
    // Leak the dir: the store lives as long as the test process.
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    std::mem::forget(dir);
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, out_rx) = tokio::sync::mpsc::channel(128);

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

    // Answer the PAT prompt.
    let mut out_rx = out_rx;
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

    (control_tx, out_rx, ingestor, task)
}

#[tokio::test]
async fn description_read_enriches_and_degrades() {
    let server = FakeGitLab::spawn(100);
    server.set_todos(vec![
        // Two todos on the same MR: the description read is memoized.
        TodoRow {
            id: 1,
            iid: 482,
            target_type: "MergeRequest",
        },
        TodoRow {
            id: 2,
            iid: 482,
            target_type: "MergeRequest",
        },
        // Issue todo whose description read fails: degrades gracefully.
        TodoRow {
            id: 4,
            iid: 12,
            target_type: "Issue",
        },
    ]);
    server.set_description(482, "Adds a token-bucket limiter to the API.");
    server.fail_description_for(12);

    let (control_tx, mut out_rx, ingestor, task) = spawn_plugin(&server).await;
    let _cursor = next_snapshot_done(&mut out_rx, &ingestor).await;

    let rows = page_rows(&ingestor);
    assert_eq!(rows.len(), 3, "all todos landed: {rows:?}");

    let mr = rows.iter().find(|r| r.native_id == "1").unwrap();
    assert!(
        mr.body_md
            .contains("Author 1 · **requested your review** in **platform / api**"),
        "{}",
        mr.body_md
    );
    assert!(mr.body_md.contains("!482"), "{}", mr.body_md);
    assert!(
        mr.body_md.contains("Adds a token-bucket limiter"),
        "description folded into body: {}",
        mr.body_md
    );
    assert_eq!(
        mr.url.as_deref(),
        Some("https://gitlab.acme.io/platform/api/-/merge_requests/482")
    );

    // The second todo on the same MR carries it too (memoized read).
    let mr2 = rows.iter().find(|r| r.native_id == "2").unwrap();
    assert!(
        mr2.body_md.contains("Adds a token-bucket limiter"),
        "{}",
        mr2.body_md
    );

    // Failed read: summary only, sync unaffected.
    let issue = rows.iter().find(|r| r.native_id == "4").unwrap();
    assert!(issue.body_md.contains("#12"), "{}", issue.body_md);
    assert!(
        issue.body_md.contains("[Open in GitLab]"),
        "{}",
        issue.body_md
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

#[tokio::test]
async fn done_todo_reconciles_on_refresh() {
    let server = FakeGitLab::spawn(2);
    server.set_todos(vec![
        TodoRow {
            id: 1,
            iid: 401,
            target_type: "MergeRequest",
        },
        TodoRow {
            id: 2,
            iid: 402,
            target_type: "MergeRequest",
        },
        TodoRow {
            id: 3,
            iid: 403,
            target_type: "Issue",
        },
    ]);

    let (control_tx, mut out_rx, ingestor, task) = spawn_plugin(&server).await;
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(cursor.get_i64("last_event_id"), Some(3));
    assert_eq!(page_rows(&ingestor).len(), 3);

    // Todo 2 gets marked done at GitLab; the next refresh's snapshot
    // no longer lists it, so the reconcile must delete exactly it —
    // transactionally with the cursor commit.
    server.mark_todo_2_done();
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(cursor.get_i64("last_event_id"), Some(3), "cursor unchanged");

    let rows = page_rows(&ingestor);
    let mut ids: Vec<&str> = rows.iter().map(|r| r.native_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["1", "3"], "done todo removed, open ones kept");

    // Cursor committed with the reconcile (same transaction).
    assert_eq!(
        ingestor
            .store()
            .load_cursor("gitlab-work")
            .unwrap()
            .unwrap()
            .get_i64("last_event_id"),
        Some(3)
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
