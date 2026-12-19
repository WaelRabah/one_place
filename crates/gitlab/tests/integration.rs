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
    /// Target's `updated_at`, emitted on every todos payload (stable
    /// unless a test moves it: the cross-poll description cache keys
    /// on it).
    updated_at: &'static str,
    /// Embedded `target.description`, when the test wants the todos
    /// payload itself to carry the text.
    embedded_description: Option<&'static str>,
}

impl TodoRow {
    fn new(id: i64, iid: i64, target_type: &'static str) -> Self {
        Self {
            id,
            iid,
            target_type,
            updated_at: "2026-12-19T02:00:00Z",
            embedded_description: None,
        }
    }

    fn with_updated_at(mut self, updated_at: &'static str) -> Self {
        self.updated_at = updated_at;
        self
    }

    fn with_embedded_description(mut self, text: &'static str) -> Self {
        self.embedded_description = Some(text);
        self
    }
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
    /// Flip to drop every todo from the listing (all marked done).
    all_done: Arc<AtomicBool>,
    /// Per-target-path description read counts (cache assertions).
    description_hits: Arc<Mutex<HashMap<String, usize>>>,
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
            all_done: Arc::new(AtomicBool::new(false)),
            description_hits: Arc::new(Mutex::new(HashMap::new())),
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

    fn mark_all_done(&self) {
        self.all_done.store(true, Ordering::SeqCst);
    }

    /// How many per-target description reads hit `path`
    /// (e.g. `/projects/7/merge_requests/482`).
    fn description_hits(&self, path: &str) -> usize {
        self.description_hits
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0)
    }

    fn total_description_hits(&self) -> usize {
        self.description_hits.lock().unwrap().values().sum()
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
                *self
                    .description_hits
                    .lock()
                    .unwrap()
                    .entry(format!("/projects/7/{segment}/{iid}"))
                    .or_insert(0) += 1;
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
        let all_done = self.all_done.load(Ordering::SeqCst);
        let done_2 = self.done_todo_2.load(Ordering::SeqCst);
        let open: Vec<TodoRow> = self
            .todos
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !all_done && !(done_2 && t.id == 2))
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
                let mut target = serde_json::json!({
                    "iid": t.iid,
                    "title": format!("Target !{} — attention needed", t.iid),
                    "web_url": format!(
                        "https://gitlab.acme.io/platform/api/-/{kind_path}/{}",
                        t.iid
                    ),
                    "updated_at": t.updated_at,
                    "state": "opened",
                    "labels": ["backend"]
                });
                if let Some(text) = t.embedded_description {
                    target["description"] = text.into();
                }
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
                    "target": target,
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

/// Wait for the next Backoff status (a failed poll reports one with
/// the error detail). Batches seen meanwhile are applied like the
/// supervisor would — a correct fetch-first plugin emits none, which
/// is exactly what the truncation test asserts on the read model.
async fn next_backoff_status(
    out_rx: &mut tokio::sync::mpsc::Receiver<PluginOutput>,
    ingestor: &Ingestor,
) -> String {
    loop {
        let output = tokio::time::timeout(Duration::from_secs(10), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::Status {
                status,
                instance: _,
            } if status.state == one_place_sdk::SyncState::Backoff => {
                return status.detail.unwrap_or_default();
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
}

fn staging_counts(store: &Store) -> (i64, i64) {
    store
        .with_read(|c| {
            let members: i64 =
                c.query_row("SELECT COUNT(*) FROM snapshot_members", [], |r| r.get(0))?;
            let attempts: i64 =
                c.query_row("SELECT COUNT(*) FROM snapshot_attempts", [], |r| r.get(0))?;
            Ok((members, attempts))
        })
        .unwrap()
}

#[tokio::test]
async fn pat_snapshot_cursor_and_refresh() {
    let server = FakeGitLab::spawn(2);
    server.set_todos(vec![
        TodoRow::new(1, 401, "MergeRequest"),
        TodoRow::new(2, 402, "MergeRequest"),
        TodoRow::new(3, 403, "Issue"),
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
    spawn_plugin_with_options(server, None).await
}

/// Like [`spawn_plugin`], with an explicit `max_pages` page budget
/// (default when `None`: the plugin's own default of 20).
async fn spawn_plugin_with_options(
    server: &FakeGitLab,
    max_pages: Option<u32>,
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
    if let Some(max_pages) = max_pages {
        options.insert("max_pages".into(), max_pages.into());
    }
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
        TodoRow::new(1, 482, "MergeRequest"),
        TodoRow::new(2, 482, "MergeRequest"),
        // Issue todo whose description read fails: degrades gracefully.
        TodoRow::new(4, 12, "Issue"),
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
        TodoRow::new(1, 401, "MergeRequest"),
        TodoRow::new(2, 402, "MergeRequest"),
        TodoRow::new(3, 403, "Issue"),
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

#[tokio::test]
async fn all_todos_done_reconciles_to_empty() {
    let server = FakeGitLab::spawn(2);
    server.set_todos(vec![
        TodoRow::new(1, 401, "MergeRequest"),
        TodoRow::new(2, 402, "MergeRequest"),
        TodoRow::new(3, 403, "Issue"),
    ]);

    let (control_tx, mut out_rx, ingestor, task) = spawn_plugin(&server).await;
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(cursor.get_i64("last_event_id"), Some(3));
    assert_eq!(page_rows(&ingestor).len(), 3);

    // Every todo gets marked done: the listing is now empty. The
    // completed empty snapshot must still reconcile — prior rows are
    // deleted and the cursor persists (not skipped as "abandoned").
    server.mark_all_done();
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(
        cursor.get_i64("last_event_id"),
        Some(3),
        "cursor is carried through an empty snapshot"
    );

    assert!(
        page_rows(&ingestor).is_empty(),
        "all rows reconciled away once the listing reaches zero"
    );
    assert_eq!(
        ingestor
            .store()
            .load_cursor("gitlab-work")
            .unwrap()
            .unwrap()
            .get_i64("last_event_id"),
        Some(3),
        "cursor persisted by the empty reconcile"
    );
    assert_eq!(
        staging_counts(ingestor.store()),
        (0, 0),
        "no staging left behind"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

#[tokio::test]
async fn truncated_listing_emits_nothing_until_budget_fits() {
    // Page size 2; the listing grows to 5 todos = 3 pages.
    let server = FakeGitLab::spawn(2);
    server.set_todos(vec![TodoRow::new(1, 401, "MergeRequest")]);

    // Budget of 1 page: the initial single-page listing succeeds and
    // commits items + cursor 1.
    let (control_tx, mut out_rx, ingestor, task) =
        spawn_plugin_with_options(&server, Some(1)).await;
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(cursor.get_i64("last_event_id"), Some(1));
    assert_eq!(page_rows(&ingestor).len(), 1);

    // The listing grows past the budget (5 todos, 3 pages): the run
    // must fail before emitting anything — prior items and cursor
    // intact, zero staging rows for the failed run.
    server.set_todos(vec![
        TodoRow::new(1, 401, "MergeRequest"),
        TodoRow::new(2, 402, "MergeRequest"),
        TodoRow::new(3, 403, "MergeRequest"),
        TodoRow::new(4, 404, "MergeRequest"),
        TodoRow::new(5, 405, "MergeRequest"),
    ]);
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let detail = next_backoff_status(&mut out_rx, &ingestor).await;
    assert!(
        detail.contains("exceeded 1 pages"),
        "truncation error surfaces: {detail}"
    );

    let rows = page_rows(&ingestor);
    assert_eq!(rows.len(), 1, "prior items retained: {rows:?}");
    assert_eq!(rows[0].native_id, "1");
    assert_eq!(
        ingestor
            .store()
            .load_cursor("gitlab-work")
            .unwrap()
            .unwrap()
            .get_i64("last_event_id"),
        Some(1),
        "prior cursor retained"
    );
    assert_eq!(
        staging_counts(ingestor.store()),
        (0, 0),
        "failed run staged nothing (no members, no attempts)"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // Same listing, budget that fits (3 pages ≤ 4): a fresh plugin
    // run stages all pages and reconciles.
    let (control_tx, mut out_rx, ingestor, task) =
        spawn_plugin_with_options(&server, Some(4)).await;
    let cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(cursor.get_i64("last_event_id"), Some(5));
    assert_eq!(page_rows(&ingestor).len(), 5);

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

#[tokio::test]
async fn description_cache_skips_unchanged_targets_and_refetches_on_change() {
    let server = FakeGitLab::spawn(100);
    server.set_todos(vec![TodoRow::new(1, 482, "MergeRequest")]);
    server.set_description(482, "First description text.");

    let (control_tx, mut out_rx, ingestor, task) = spawn_plugin(&server).await;
    let _cursor = next_snapshot_done(&mut out_rx, &ingestor).await;

    let path = "/projects/7/merge_requests/482";
    assert_eq!(server.description_hits(path), 1, "first poll reads once");
    let row = page_rows(&ingestor).into_iter().next().unwrap();
    assert!(
        row.body_md.contains("First description text."),
        "{}",
        row.body_md
    );

    // Second poll, target unchanged (same updated_at): zero
    // description reads, body intact.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let _cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(
        server.description_hits(path),
        1,
        "unchanged updated_at must not re-read"
    );
    let row = page_rows(&ingestor).into_iter().next().unwrap();
    assert!(
        row.body_md.contains("First description text."),
        "cached body kept: {}",
        row.body_md
    );

    // The MR changes (new updated_at, new description): the next poll
    // refetches exactly once and renders the new text.
    server.set_description(482, "Second description text.");
    server.set_todos(vec![
        TodoRow::new(1, 482, "MergeRequest").with_updated_at("2026-12-19T03:00:00Z")
    ]);
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let _cursor = next_snapshot_done(&mut out_rx, &ingestor).await;
    assert_eq!(
        server.description_hits(path),
        2,
        "changed updated_at refetches"
    );
    let row = page_rows(&ingestor).into_iter().next().unwrap();
    assert!(
        row.body_md.contains("Second description text."),
        "updated body rendered: {}",
        row.body_md
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

#[tokio::test]
async fn embedded_target_description_skips_the_read_entirely() {
    let server = FakeGitLab::spawn(100);
    server.set_todos(vec![TodoRow::new(1, 482, "MergeRequest")
        .with_embedded_description("Embedded body from the todos payload.")]);
    // A per-target read would return different text — it must never happen.
    server.set_description(482, "must never be read");

    let (control_tx, mut out_rx, ingestor, task) = spawn_plugin(&server).await;
    let _cursor = next_snapshot_done(&mut out_rx, &ingestor).await;

    assert_eq!(
        server.total_description_hits(),
        0,
        "embedded description means zero per-target reads"
    );
    let row = page_rows(&ingestor).into_iter().next().unwrap();
    assert!(
        row.body_md
            .contains("Embedded body from the todos payload."),
        "{}",
        row.body_md
    );
    assert!(!row.body_md.contains("must never be read"));

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
