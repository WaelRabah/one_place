//! Slack plugin integration: a fake Slack Web API on localhost drives
//! the full first part of the plan — token prompt, auth.test, identity
//! cache, channel/DM enumeration (cursor-paginated), backfill snapshot
//! with thread expansion, watermarks, then a delta poll where new
//! messages arrive unread.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::{AuthAnswer, ControlMsg, PluginOutput, SecretStore, SourcePlugin};
use one_place_slack::SlackPlugin;

/// Per-test fake state. The default fixtures reproduce the original
/// FakeSlack behaviour; tests can override `channels` with paginated
/// histories and inject a failure on the Nth history page for one
/// channel (1-based: `fail_on_page = Some(2)` serves page 1, then errors
/// on page 2). `page_requests` records
/// `(channel, limit, had_cursor, oldest)`.
/// One recorded `conversations.history` request:
/// `(channel, limit, had_cursor, oldest)`.
type PageRequest = (String, usize, bool, Option<String>);

#[derive(Clone)]
struct FakeConfig {
    channels: HashMap<String, Vec<serde_json::Value>>,
    fail_on_page: Option<usize>,
    fail_channel: Option<String>,
    /// Mutable switch for the failure injection (heal mid-test).
    fail_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Per-server switch: when true, the default C1/D1 fixtures serve
    /// an extra "new" message (the delta arrival). Scoped to this
    /// `FakeSlack` instance so parallel tests cannot flip each
    /// other's fixtures.
    new_message: Arc<AtomicBool>,
    page_requests: Arc<Mutex<Vec<PageRequest>>>,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            channels: HashMap::new(),
            fail_on_page: None,
            fail_channel: None,
            fail_enabled: None,
            new_message: Arc::new(AtomicBool::new(false)),
            page_requests: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

struct FakeSlack {
    listener: TcpListener,
    config: FakeConfig,
}

impl FakeSlack {
    fn spawn() -> Arc<Self> {
        Self::spawn_with(FakeConfig::default())
    }

    fn spawn_with(config: FakeConfig) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self { listener, config });
        let task_server = Arc::clone(&server);
        std::thread::spawn(move || task_server.serve());
        server
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    /// Flip this server's "serve a new message" switch (scoped per
    /// instance — never touches other tests' servers).
    fn set_new_message(&self, on: bool) {
        self.config.new_message.store(on, Ordering::SeqCst);
    }

    fn serve(&self) {
        for stream in self.listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 8192];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = request.lines().next().unwrap_or_default().to_owned();
            let authorized = request.lines().any(|l| {
                let lower = l.to_ascii_lowercase();
                lower.starts_with("authorization: bearer xoxp-")
                    || lower.starts_with("authorization: bearer xapp-")
            });

            let path_query = first_line.split(' ').nth(1).unwrap_or_default();
            let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));
            let params: Vec<(String, String)> = url_decode_query(query).unwrap_or_default();
            let param = |name: &str| {
                params
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.to_owned())
            };
            let types = param("types").unwrap_or_default();
            let channel = param("channel");
            let oldest = param("oldest");
            let cursor = param("cursor");
            let limit: usize = param("limit").and_then(|l| l.parse().ok()).unwrap_or(200);

            let (status, body) = self.respond(
                authorized,
                path,
                &types,
                channel.as_deref(),
                oldest.as_deref(),
                cursor.as_deref(),
                limit,
                self.config.new_message.load(Ordering::SeqCst),
            );
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn respond(
        &self,
        authorized: bool,
        path: &str,
        types: &str,
        channel: Option<&str>,
        oldest: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
        new_message: bool,
    ) -> (&'static str, String) {
        if !authorized {
            return (
                "401 Unauthorized",
                r#"{"ok":false,"error":"not_authed"}"#.into(),
            );
        }
        match path {
            "/api/auth.test" => (
                "200 OK",
                r#"{"ok":true,"url":"http://fake","user":"wael","user_id":"U0","team":"Acme"}"#.into(),
            ),
            "/api/apps.connections.open" => (
                "200 OK",
                r#"{"ok":true,"url":"wss://fake.local/ws"}"#.into(),
            ),
            "/api/users.list" => (
                "200 OK",
                r#"{"ok":true,"members":[
                    {"id":"U0","profile":{"display_name":"wael","real_name":"Wael Rabah"}},
                    {"id":"U1","profile":{"display_name":"priya","real_name":"Priya Nair"}},
                    {"id":"U77","profile":{"display_name":"","real_name":"Dana Chen"}}
                ]}"#.into(),
            ),
            "/api/conversations.list" if types.contains("im") => (
                "200 OK",
                r#"{"ok":true,"channels":[
                    {"id":"D1","name":null,"is_archived":false,"is_im":true,"user":"U77"}
                ]}"#.into(),
            ),
            "/api/conversations.list" => (
                "200 OK",
                r#"{"ok":true,"channels":[
                    {"id":"C1","name":"eng-platform","is_archived":false,"is_im":false},
                    {"id":"C2","name":"old-archived","is_archived":true,"is_im":false}
                ]}"#.into(),
            ),
            "/api/conversations.history" => {
                let Some(channel) = channel else { return ("400", "[]".into()) };
                self.config
                    .page_requests
                    .lock()
                    .unwrap()
                    .push((channel.to_owned(), limit, cursor.is_some(), oldest.map(str::to_owned)));
                // Failure injection: error on the Nth page (1-based) for
                // the configured channel. Page numbering is derived from
                // the cursor offset, so page 1 (no cursor) always serves.
                let offset = cursor
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(0);
                // Pages are 1-based in request order: no cursor = page 1;
                // cursor = "200" (offset 200, limit 200) = page 2, etc.
                // (Offset-based page numbers keep fail injection stable
                // when an earlier partial poll consumed page 1 only.)
                let page_no = if offset == 0 { 1 } else { offset / limit.max(1) + 1 };
                let fail_armed = self
                    .config
                    .fail_enabled
                    .as_ref()
                    .map(|flag| flag.load(Ordering::SeqCst))
                    .unwrap_or(true);
                if fail_armed
                    && self.config.fail_on_page == Some(page_no)
                    && self
                        .config
                        .fail_channel
                        .as_deref()
                        .is_none_or(|c| c == channel)
                {
                    return (
                        "200 OK",
                        r#"{"ok":false,"error":"internal_error"}"#.into(),
                    );
                }
                let mut messages: Vec<serde_json::Value> = Vec::new();
                if let Some(custom) = self.config.channels.get(channel) {
                    messages = custom.clone();
                } else if channel == "C1" {
                    messages.push(serde_json::json!({
                        "ts": "1712345678.000100",
                        "text": "can you look at MR !482?",
                        "user": "U1",
                        "thread_ts": "1712345678.000100",
                        "reply_count": 1
                    }));
                    if new_message {
                        messages.push(serde_json::json!({
                            "ts": "1712399999.000200",
                            "text": "<@U0> deploy is green, ship it",
                            "user": "U1"
                        }));
                    }
                } else if channel == "D1" {
                    messages.push(serde_json::json!({
                        "ts": "1712345999.000300",
                        "text": "vendor quote attached",
                        "user": "U77"
                    }));
                    if new_message {
                        messages.push(serde_json::json!({
                            "ts": "1712399999.000400",
                            "text": "one more thing",
                            "user": "U77"
                        }));
                    }
                }
                // Delta filter (oldest), newest-first, then paginate by
                // cursor (offset) + limit, Slack-style.
                let watermark = oldest.and_then(|o| o.parse::<f64>().ok()).unwrap_or(0.0);
                let mut filtered: Vec<serde_json::Value> = messages
                    .into_iter()
                    .filter(|m| {
                        let ts: f64 = m["ts"].as_str().unwrap().parse().unwrap();
                        ts > watermark
                    })
                    .collect();
                filtered.sort_by(|a, b| {
                    let ta: f64 = a["ts"].as_str().unwrap().parse().unwrap();
                    let tb: f64 = b["ts"].as_str().unwrap().parse().unwrap();
                    tb.partial_cmp(&ta).unwrap_or(std::cmp::Ordering::Equal)
                });
                let total = filtered.len();
                let start = offset.min(total);
                let take = limit.max(1);
                let end = (start + take).min(total);
                let page: Vec<serde_json::Value> = filtered[start..end].to_vec();
                let has_more = end < total;
                let next_cursor = if has_more { end.to_string() } else { String::new() };
                (
                    "200 OK",
                    serde_json::json!({
                        "ok": true,
                        "messages": page,
                        "has_more": has_more,
                        "response_metadata": { "next_cursor": next_cursor }
                    })
                    .to_string(),
                )
            }
            "/api/conversations.replies" => (
                "200 OK",
                r#"{"ok":true,"messages":[
                    {"ts":"1712345678.000100","text":"can you look at MR !482?","user":"U1","thread_ts":"1712345678.000100","reply_count":0},
                    {"ts":"1712345700.000500","text":"rebased this morning, should be clean","user":"U77","thread_ts":"1712345678.000100","reply_count":0}
                ]}"#.into(),
            ),
            _ => ("404 Not Found", "{}".into()),
        }
    }
}

/// Minimal percent-decoding for the fake's query strings (cursors in
/// these tests are plain offsets; real Slack cursors are opaque).
fn url_decode_query(query: &str) -> Option<Vec<(String, String)>> {
    Some(
        query
            .split('&')
            .filter_map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (percent_decode(k), percent_decode(&v.replace('+', " "))))
            })
            .collect(),
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Shared test plumbing
// ---------------------------------------------------------------------------

fn make_ctx(
    instance: &str,
    base_url: &str,
    extra_options: Vec<(&str, serde_json::Value)>,
    cursor: one_place_sdk::Cursor,
    secrets: Arc<dyn one_place_sdk::SecretStore>,
) -> PluginContext {
    let mut options = serde_json::Map::new();
    options.insert("base_url".into(), base_url.into());
    options.insert("poll_secs".into(), 3600u64.into());
    for (key, value) in extra_options {
        options.insert(key.into(), value);
    }
    PluginContext {
        instance: instance.to_owned(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(secrets, instance),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor,
    }
}

fn msg(ts: &str, text: &str, user: &str) -> serde_json::Value {
    serde_json::json!({ "ts": ts, "text": text, "user": user })
}

/// Deterministic DM fixture for the bulk tests: exactly one message,
/// independent of the per-server "new message" switch the legacy test
/// flips (which would otherwise race under parallel test execution).
fn dm_fixture() -> Vec<serde_json::Value> {
    vec![msg("1712345999.000300", "vendor quote attached", "U77")]
}

/// `n` messages with ts `base + i` (seconds), newest-first would be the
/// reverse; the fake sorts newest-first itself. Returns (messages,
/// max_ts).
fn bulk_messages(base: f64, n: usize) -> (Vec<serde_json::Value>, f64) {
    let messages: Vec<serde_json::Value> = (0..n)
        .map(|i| {
            msg(
                &format!("{:.6}", base + i as f64),
                &format!("bulk {i}"),
                "U1",
            )
        })
        .collect();
    (messages, base + (n.saturating_sub(1)) as f64)
}

fn store_page(ingestor: &Ingestor, limit: u32) -> Vec<one_place_core::store::ItemRow> {
    ingestor
        .store()
        .page(&PageQuery {
            limit,
            ..Default::default()
        })
        .unwrap()
}

async fn wait_for_batch(
    out_rx: &mut tokio::sync::mpsc::Receiver<PluginOutput>,
    timeout: Duration,
) -> one_place_sdk::SyncBatch {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "no batch within timeout"
        );
        // Always wait for the full remaining budget (never a fixed 2s
        // slice), so slow parallel CI cannot starve the recv.
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let output = tokio::time::timeout(remaining.max(Duration::from_secs(1)), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            return batch;
        }
    }
}

/// Wait for batches until `deadline`, handing each to `handle`
/// (which returns true when every expected batch has arrived).
/// Each recv uses the FULL remaining budget (never a fixed slice),
/// so one slow stretch in parallel CI cannot starve the wait the
/// way the old `wait_for_batch(.., 2s)` inside a 5–10s deadline
/// loop did.
async fn collect_until(
    out_rx: &mut tokio::sync::mpsc::Receiver<PluginOutput>,
    deadline: std::time::Instant,
    mut handle: impl FnMut(&one_place_sdk::SyncBatch) -> bool,
) {
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "collect_until deadline exceeded"
        );
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let output = tokio::time::timeout(remaining.max(Duration::from_millis(200)), out_rx.recv())
            .await
            .expect("output within deadline")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            if handle(&batch) {
                return;
            }
        }
    }
}

fn cursor_latest(cursor: &one_place_sdk::Cursor, channel: &str) -> Option<f64> {
    cursor.get_f64(&format!("channels.{channel}.latest"))
}

#[tokio::test]
async fn backfill_snapshot_then_delta_arrives_unread() {
    let server = FakeSlack::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let mut options = serde_json::Map::new();
    options.insert("base_url".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    let ctx = PluginContext {
        instance: "slack-acme".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(
            Arc::new(one_place_sdk::InMemorySecretStore::default()),
            "slack-acme",
        ),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor: Default::default(),
    };

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // Token prompt -> answer.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no auth prompt");
        match out_rx.recv().await.expect("channel open") {
            PluginOutput::Auth { .. } => break,
            _ => continue,
        }
    }
    control_tx
        .send(ControlMsg::AuthAnswer(AuthAnswer::Secret(
            "xoxp-test".into(),
        )))
        .await
        .unwrap();

    // Backfill: batches (DM, channel history, thread replies) then Done.
    let mut batch_count = 0;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "backfill stages");
                batch_count += 1;
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                instance,
                snapshot_id: _,
                cursor,
            } => {
                assert_eq!(instance, "slack-acme");
                // Watermarks for D1 + C1 (C2 archived, ignored) and the
                // identity cache persisted. The watermark is the newest
                // ts each channel backed up.
                let cursor = cursor.expect("watermarks + identity cache");
                assert!(cursor.get("channels.D1.latest").is_some());
                assert!(cursor.get("channels.C1.latest").is_some());
                assert!(
                    cursor.get("channels.C2.latest").is_none(),
                    "archived skipped"
                );
                assert_eq!(cursor.get_str("users.U1"), Some("priya"));
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        batch_count >= 3,
        "dm + channel + replies pages, got {batch_count}"
    );

    // Read model: backfill all arrived read; thread grouped; DM attention.
    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    // Backfill set: C1 parent + reply, DM message. (Reply of C1 also
    // appears since replies map with the same thread id.)
    assert!(rows.len() >= 3, "backfill rows: {}", rows.len());
    assert!(
        rows.iter().all(|r| !r.unread()),
        "backfill history arrives read"
    );
    let dm = rows
        .iter()
        .find(|r| r.native_id.starts_with("D1:"))
        .unwrap();
    assert!(dm.attention, "DMs need you");
    let dm_actor = &dm.actor;
    assert!(
        dm_actor.contains("Dana"),
        "identity cache resolved U77 -> real name, got {dm_actor}"
    );
    let thread = ingestor
        .store()
        .thread_for("slack-acme", "C1:1712345678.000100")
        .unwrap();
    assert!(
        thread.len() >= 2,
        "thread parent + replies, got {}",
        thread.len()
    );

    // This server now serves one new message per conversation.
    server.set_new_message(true);

    // Refresh -> delta batch: new messages arrive UNREAD.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    // Collect with the FULL remaining budget (never a fixed 2s slice
    // per loop) until both new arrivals have landed unread. Each
    // channel emits its own batch (one DM + one mention).
    collect_until(&mut out_rx, deadline, |batch| {
        assert!(batch.snapshot_id.is_none(), "delta is incremental");
        ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        let rows = ingestor
            .store()
            .page(&PageQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        let new_unread: Vec<_> = rows.iter().filter(|r| r.unread()).collect();
        if new_unread.len() >= 2 {
            assert_eq!(new_unread.len(), 2, "one new DM + one mention");
            assert!(new_unread.iter().all(|r| r.attention), "mention + dm");
            return true;
        }
        false
    })
    .await;

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

// ---------------------------------------------------------------------------
// Socket Mode (step 13, ADR 0004)
// ---------------------------------------------------------------------------

/// In-memory Socket Mode transport: preloaded envelopes in, acks out.
struct FakeSocket {
    rx: tokio::sync::mpsc::Receiver<serde_json::Value>,
    acks: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl one_place_slack::socket::SocketTransport for FakeSocket {
    async fn next_envelope(&mut self) -> Option<serde_json::Value> {
        self.rx.recv().await
    }

    async fn send(&mut self, text: &str) -> Result<(), one_place_sdk::PluginError> {
        self.acks.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

fn events_envelope(id: &str, event: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "type": "events_api",
        "envelope_id": id,
        "payload": { "type": "event_callback", "event": event }
    })
}

#[tokio::test]
async fn socket_mode_delivers_live_events_unread_and_advances_watermarks() {
    // Custom fixtures identical to the defaults minus the default
    // fixtures' "new message" sensitivity: this server's own switch
    // stays off whatever the parallel legacy test does with its
    // server, so this test's backfill is unperturbed (its Refresh
    // store-unchanged assertion keys off the exact post-backfill
    // row count).
    let mut config = FakeConfig::default();
    config.channels.insert(
        "C1".into(),
        vec![serde_json::json!({
            "ts": "1712345678.000100",
            "text": "can you look at MR !482?",
            "user": "U1",
            "thread_ts": "1712345678.000100",
            "reply_count": 1
        })],
    );
    config.channels.insert("D1".into(), dm_fixture());
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // Socket injection: envelopes in, acks recorded. The receiver is
    // consumed on the (single) connect.
    let (env_tx, env_rx) = tokio::sync::mpsc::channel(16);
    let env_rx = std::sync::Mutex::new(Some(env_rx));
    let acks: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let acks_for_connector = Arc::clone(&acks);
    let connector: one_place_slack::socket::SocketConnector = Arc::new(move |url| {
        assert_eq!(url, "wss://fake.local/ws", "apps.connections.open url");
        let rx = env_rx.lock().unwrap().take().expect("one connect");
        Box::new(FakeSocket {
            rx,
            acks: Arc::clone(&acks_for_connector),
        })
    });

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let mut options = serde_json::Map::new();
    options.insert("base_url".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    options.insert("socket_mode".into(), true.into());
    let secrets = one_place_sdk::InMemorySecretStore::default();
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    secrets.set("slack-acme", "app_token", "xapp-test").unwrap();
    let ctx = PluginContext {
        instance: "slack-acme".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(Arc::new(secrets), "slack-acme"),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor: Default::default(),
    };

    let plugin = Arc::new(SlackPlugin::with_socket_connector(connector));
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // Backfill first (no auth prompts: both secrets preloaded).
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "backfill stages");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    let read_model = |needle: &str| {
        ingestor
            .store()
            .page(&PageQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .find(|r| r.native_id.contains(needle))
    };
    let store_count = |ingestor: &Ingestor| ingestor.store().counts(None, &None).unwrap().total;

    // A re-delivery of the backfilled parent (same native_id): its
    // content is identical, so the store no-ops it (and the socket
    // seen-set suppresses a batch). The watermark never gates this —
    // see socket tests (d)/(e) for older-but-unseen and edited cases.
    env_tx
        .send(events_envelope(
            "e-dup",
            serde_json::json!({
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "text": "can you look at MR !482?",
                "ts": "1712345678.000100",
                "thread_ts": "1712345678.000100"
            }),
        ))
        .await
        .unwrap();

    // A live mention, newer than the watermark: lands unread + attention.
    env_tx
        .send(events_envelope(
            "e1",
            serde_json::json!({
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "text": "<@U0> hotfix needed in billing",
                "ts": "1712450000.000900"
            }),
        ))
        .await
        .unwrap();

    let baseline = store_count(&ingestor);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no socket batch");
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let output = tokio::time::timeout(remaining.max(Duration::from_millis(200)), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        let batch = match output {
            PluginOutput::Batch(batch) => batch,
            _ => continue,
        };
        assert!(batch.snapshot_id.is_none(), "socket batch is incremental");
        let report = ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        // Ignore the dup re-delivery batch (or its absence): wait until
        // the live message actually landed (count grew by one).
        if store_count(&ingestor) == baseline + 1 && read_model("1712450000.000900").is_some() {
            let _ = report;
            break;
        }
    }
    let hotfix = read_model("1712450000.000900").expect("live message landed");
    assert!(hotfix.unread(), "socket arrivals are unread");
    assert!(hotfix.attention, "mention needs you");
    assert_eq!(hotfix.kind, one_place_sdk::EventKind::Mention);

    // Deletion of the live message: explicit removal.
    env_tx
        .send(events_envelope(
            "e2",
            serde_json::json!({
                "type": "message",
                "subtype": "message_deleted",
                "channel": "C1",
                "deleted_ts": "1712450000.000900"
            }),
        ))
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no removal batch");
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let output = tokio::time::timeout(remaining.max(Duration::from_millis(200)), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            if read_model("1712450000.000900").is_none() {
                break;
            }
        }
    }

    // Refresh: the safety-net poll must not re-deliver the socket
    // message (watermark advanced) nor the deleted one. Synchronize
    // on the batch the poll itself emits: the socket path ALWAYS
    // emits one batch per poll — items when anything changed, a
    // cursor-only batch when the poll advanced a watermark/flag
    // with nothing to ride on (see `poll_incremental`'s tail
    // emission) — so this wait no longer depends on a batch
    // *arriving* by luck (the old code timed out deterministically
    // in isolation: with this server's new-message switch off, the
    // poll found nothing new and emitted nothing at all). Absent
    // that batch,
    // fall back to the store-unchanged assertion below over a short
    // settle window, so a regression to silent polls still fails
    // loudly here instead of hanging.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    collect_until(&mut out_rx, deadline, |batch| {
        if !batch.items.is_empty() {
            ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        }
        true // any batch: the poll emitted (items or cursor-only)
    })
    .await;
    assert!(
        read_model("1712450000.000900").is_none(),
        "deleted message stays deleted after poll"
    );
    // Explicit store-unchanged assertion: the safety-net poll
    // re-delivered nothing — the row count is exactly what it was
    // after the deletion (backfill rows minus the deleted live
    // message), and no socket/deleted ts reappeared.
    assert_eq!(
        store_count(&ingestor),
        baseline,
        "refresh poll changed nothing (dup suppressed, watermark advanced, deletion held)"
    );

    // Every envelope got an ack.
    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
    let acked = acks.lock().unwrap();
    assert!(
        acked.iter().any(|a| a.contains("e-dup")),
        "duplicates are still acked: {acked:?}"
    );
    assert!(acked.iter().any(|a| a.contains("e1")));
    assert!(acked.iter().any(|a| a.contains("e2")));
}

// ---------------------------------------------------------------------------
// Sync correctness (S1a): paginated history, honest watermarks, batch cap,
// socket edits + out-of-order retention.
// ---------------------------------------------------------------------------

/// (a) Delta with >200 new messages paginates with zero loss and the
/// watermark lands exactly on the max fetched ts.
#[tokio::test]
async fn delta_paginates_beyond_200_with_zero_loss_and_watermark_at_max() {
    // 450 messages: page 1 (200 newest), page 2 (200), page 3 (50).
    let base = 1_712_400_000.0;
    let (bulk, max_ts) = bulk_messages(base, 450);
    let min_ts = base;
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), bulk);
    config.channels.insert("D1".into(), dm_fixture());
    let requests = Arc::clone(&config.page_requests);
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // Start from a watermark BELOW everything: this poll is a delta that
    // must page through all 450.
    let mut start_cursor = one_place_sdk::Cursor::new();
    start_cursor.set("channels.C1.latest", min_ts - 1.0);
    // Identity cache warm so bootstrap skips users.list (already handled
    // by the fake either way).
    start_cursor.set("users.U1", "priya".to_owned());

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        start_cursor,
        secrets.clone(),
    );
    // Preload the token so there is no auth prompt.
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // Poll is incremental (channels present in cursor): collect C1
    // batches until we have all 450 items (chunks of ≤400: 400 + 50).
    // (D1's delta batch may interleave; it is drained and ignored for
    // the C1 accounting but still applied.)
    let mut received: Vec<one_place_sdk::item::Item> = Vec::new();
    let mut batch_sizes: Vec<usize> = Vec::new();
    let mut cursor_commits = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    // Full remaining budget per recv (never a fixed 2s slice inside
    // the 10s deadline).
    collect_until(&mut out_rx, deadline, |batch| {
        assert!(
            batch.items.len() <= 400,
            "batch over cap: {}",
            batch.items.len()
        );
        if let Some(cursor) = &batch.cursor {
            if cursor_latest(cursor, "C1") == Some(max_ts) {
                cursor_commits += 1;
            }
        }
        ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        if batch
            .items
            .iter()
            .all(|i| i.key.native_id.starts_with("C1:"))
        {
            batch_sizes.push(batch.items.len());
            received.extend(batch.items.iter().cloned());
        }
        received.len() >= 450
    })
    .await;
    assert_eq!(received.len(), 450, "zero loss across pages");
    assert_eq!(batch_sizes, vec![400, 50], "chunked at 400");
    assert_eq!(cursor_commits, 1, "cursor committed once, on final chunk");

    let ids: HashSet<_> = received.iter().map(|i| i.key.native_id.clone()).collect();
    assert_eq!(ids.len(), 450, "no duplicates");

    // The fake saw three pages for C1, each limit=200, cursors after page 1.
    {
        let reqs = requests.lock().unwrap();
        let c1: Vec<_> = reqs.iter().filter(|(ch, _, _, _)| ch == "C1").collect();
        assert!(
            c1.len() >= 3,
            "expected ≥3 history pages, got {:?}",
            c1.len()
        );
        assert!(
            c1.iter().all(|(_, limit, _, _)| *limit == 200),
            "every page requests limit=200: {:?}",
            c1
        );
        assert!(
            !c1[0].2 && c1[1].2 && c1[2].2,
            "cursor on pages 2+: {:?}",
            c1
        );
    }

    // Store agrees: C1 holds every delta message (counts() is unclamped;
    // page() itself clamps to 500 rows).
    let total = ingestor.store().counts(None, &None).unwrap().total;
    assert_eq!(total, 451, "450 C1 + 1 default DM delta");
    let rows = store_page(&ingestor, 500);
    let c1_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.native_id.starts_with("C1:"))
        .collect();
    assert_eq!(c1_rows.len(), 450, "store holds every delta message");

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// (b) A page error mid-delta must NOT advance the watermark: history
/// is newest-first, so page 1 holds the newest 200 and its max is the
/// global max — advancing to it would skip the unfetched older tail
/// forever. The fetched page is still emitted, the watermark stays at
/// its pre-poll value, and once the fake heals the next poll recovers
/// the whole range with zero loss (store dedupes by native_id).
/// (Contrast: a *budget* stop via `history_limit` deliberately fetches
/// only the newest N and DOES set the watermark — see the
/// `history_limit` doc in model.rs.)
#[tokio::test]
async fn delta_page_failure_leaves_watermark_unchanged() {
    let base = 1_712_400_000.0;
    let (bulk, max_ts) = bulk_messages(base, 450);
    let start_wm = base - 1.0;
    // Mutable failure flag shared with the fake so the test can heal it.
    let fail_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), bulk);
    config.channels.insert("D1".into(), dm_fixture());
    config.fail_on_page = Some(2);
    config.fail_channel = Some("C1".into());
    config.fail_enabled = Some(Arc::clone(&fail_enabled));
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let mut start_cursor = one_place_sdk::Cursor::new();
    start_cursor.set("channels.C1.latest", start_wm);
    start_cursor.set("users.U1", "priya".to_owned());

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        start_cursor,
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // First poll: page 1 (200 newest) lands, page 2 errors -> partial
    // batch emitted, but the watermark must NOT move (it stays at
    // start_wm). (D1's batch may arrive first; skip non-C1 batches.)
    let mut batch = wait_for_batch(&mut out_rx, Duration::from_secs(5)).await;
    while !batch
        .items
        .iter()
        .all(|i| i.key.native_id.starts_with("C1:"))
    {
        ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        batch = wait_for_batch(&mut out_rx, Duration::from_secs(5)).await;
    }
    ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
    assert_eq!(batch.items.len(), 200, "only page 1 fetched");
    let cursor = batch.cursor.clone().expect("cursor on (only) chunk");
    let wm = cursor_latest(&cursor, "C1").unwrap();
    assert_eq!(wm, start_wm, "watermark unchanged after incomplete paging");
    assert!(wm < max_ts, "watermark must not pass unfetched pages");

    // Only page 1 landed in the store.
    {
        let rows = store_page(&ingestor, 500);
        let c1_now = rows
            .iter()
            .filter(|r| r.native_id.starts_with("C1:"))
            .count();
        assert_eq!(c1_now, 200, "only fetched page stored");
    }

    // Heal the fake and refresh: the whole range re-fetches from the
    // unchanged watermark; the store dedupes the 200 already present
    // and the remaining 250 arrive — zero loss overall. (D1's
    // re-delivery is the same native_id, deduped likewise.)
    fail_enabled.store(false, Ordering::SeqCst);
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let mut healed = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    // Full remaining budget per recv (never a fixed 2s slice).
    collect_until(&mut out_rx, deadline, |b| {
        let is_c1 = b.items.iter().all(|i| i.key.native_id.starts_with("C1:"));
        ingestor.handle(PluginOutput::Batch(b.clone())).unwrap();
        if is_c1 {
            healed += b.items.len();
            if let Some(cur) = &b.cursor {
                if b.items.len() == 50 || healed >= 450 {
                    assert_eq!(
                        cursor_latest(cur, "C1"),
                        Some(max_ts),
                        "complete fetch advances watermark to max fetched"
                    );
                }
            }
        }
        healed >= 450
    })
    .await;
    assert_eq!(healed, 450, "recovery re-fetched the full range");
    // Store: exactly the 450 C1 messages (dedupe by native_id across the
    // two polls) + the DM (its watermark was unset in the start cursor,
    // so its single default message arrives once per poll as an upsert
    // of the same native_id — one row).
    let total = ingestor.store().counts(None, &None).unwrap().total;
    assert_eq!(
        total, 451,
        "zero loss after heal (450 C1 + 1 DM deduplicated)"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// (c) Batch cap: many messages -> every batch ≤400 (asserted via the
/// captured PluginOutputs), cursor committed only via the final chunk
/// (incremental here; snapshot pages carry no cursor at all), and the
/// store count matches the emitted total.
#[tokio::test]
async fn emitted_batches_never_exceed_400_and_store_matches() {
    let base = 1_712_400_000.0;
    let (bulk, _max_ts) = bulk_messages(base, 1000);
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), bulk);
    config.channels.insert("D1".into(), dm_fixture());
    // Also a small DM so backfill has two channels; snapshot batches for
    // C1 must chunk 1000 -> 400+400+200, all ≤400, none carrying a cursor.
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    let mut total_items = 0usize;
    let mut snapshot_sizes: Vec<usize> = Vec::new();
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(
                    batch.items.len() <= 400,
                    "batch over cap: {}",
                    batch.items.len()
                );
                assert!(
                    batch.cursor.is_none(),
                    "snapshot pages never carry the cursor (commits at SnapshotDone)"
                );
                assert!(batch.snapshot_id.is_some(), "backfill stages");
                snapshot_sizes.push(batch.items.len());
                total_items += batch.items.len();
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    // C1: 1000 -> 400+400+200. D1: 1 default message -> [1].
    assert!(
        snapshot_sizes.contains(&400),
        "expected full 400 chunks, got {snapshot_sizes:?}"
    );
    assert_eq!(total_items, 1001, "1000 bulk + 1 default DM");

    // counts() is unclamped (page() itself clamps to 500 rows).
    let total = ingestor.store().counts(None, &None).unwrap().total;
    assert_eq!(
        total as usize, 1001,
        "store count consistent with emitted batches"
    );
    let rows = store_page(&ingestor, 500);
    let c1 = rows
        .iter()
        .filter(|r| r.native_id.starts_with("C1:"))
        .count();
    assert_eq!(
        c1, 500,
        "page clamps at 500 rows; counts() above is the full total"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

struct SocketSetup {
    control_tx: tokio::sync::mpsc::Sender<ControlMsg>,
    env_tx: tokio::sync::mpsc::Sender<serde_json::Value>,
    out_rx: tokio::sync::mpsc::Receiver<PluginOutput>,
    task: tokio::task::JoinHandle<()>,
}

fn socket_test_setup() -> (SocketSetup, Ingestor) {
    let server = FakeSlack::spawn();

    let dir = tempfile::tempdir().unwrap();
    // Leak the tempdir path's lifetime into the store path: the store
    // file lives under it for the test's duration (tempdir drop at test
    // end removes it). Keep the handle alive via Box::leak-friendly
    // pattern: store the dir inside SocketSetup? Simpler: use a
    // per-test unique path under the system temp via tempfile::tempdir
    // and forget it — tests are short and /tmp cleanup is not asserted.
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    std::mem::forget(dir);
    let ingestor = Ingestor::new(Arc::new(store));

    let (env_tx, env_rx) = tokio::sync::mpsc::channel(16);
    let env_rx = std::sync::Mutex::new(Some(env_rx));
    let acks: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let acks_for_connector = Arc::clone(&acks);
    let connector: one_place_slack::socket::SocketConnector = Arc::new(move |url| {
        assert_eq!(url, "wss://fake.local/ws");
        let rx = env_rx.lock().unwrap().take().expect("one connect");
        Box::new(FakeSocket {
            rx,
            acks: Arc::clone(&acks_for_connector),
        })
    });

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, out_rx) = tokio::sync::mpsc::channel(64);

    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    secrets.set("slack-acme", "app_token", "xapp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![("socket_mode", true.into())],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::with_socket_connector(connector));
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    (
        SocketSetup {
            control_tx,
            env_tx,
            out_rx,
            task,
        },
        ingestor,
    )
}

async fn drain_backfill(
    out_rx: &mut tokio::sync::mpsc::Receiver<PluginOutput>,
    ingestor: &Ingestor,
) {
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "backfill stages");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
}

async fn shutdown_setup(setup: SocketSetup) {
    setup.control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), setup.task)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// (d) Socket `message_changed` updates the body under the same
/// native_id (store-level assertion on body_md).
#[tokio::test]
async fn socket_message_changed_updates_body() {
    let (mut setup, ingestor) = socket_test_setup();
    drain_backfill(&mut setup.out_rx, &ingestor).await;

    let store = ingestor.store();
    let before = store
        .get_item("slack-acme", "C1:1712345678.000100")
        .unwrap()
        .expect("backfilled parent");
    assert_eq!(before.body_md, "can you look at MR !482?");

    // Edit envelope: subtype message_changed, event.message = edited.
    setup
        .env_tx
        .send(events_envelope(
            "e-edit",
            serde_json::json!({
                "type": "message",
                "subtype": "message_changed",
                "channel": "C1",
                "message": {
                    "type": "message",
                    "user": "U1",
                    "text": "can you look at MR !483? rebased",
                    "ts": "1712345678.000100",
                    "thread_ts": "1712345678.000100"
                },
                "previous_message": {
                    "type": "message",
                    "user": "U1",
                    "text": "can you look at MR !482?",
                    "ts": "1712345678.000100"
                }
            }),
        ))
        .await
        .unwrap();

    // Wait for the edit batch and apply it (full remaining budget
    // per recv, never a fixed 2s slice).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    collect_until(&mut setup.out_rx, deadline, |batch| {
        assert!(!batch.items.is_empty(), "edit batch carries the item");
        ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        let row = store
            .get_item("slack-acme", "C1:1712345678.000100")
            .unwrap()
            .expect("parent still present");
        row.body_md.contains("!483")
    })
    .await;
    let row = store
        .get_item("slack-acme", "C1:1712345678.000100")
        .unwrap()
        .expect("parent present");
    assert!(
        row.body_md.contains("!483"),
        "edited body stored, got {:?}",
        row.body_md
    );
    assert!(
        row.title_md.contains("!483"),
        "title follows body first line, got {:?}",
        row.title_md
    );

    shutdown_setup(setup).await;
}

/// (e) An out-of-order older socket message (ts below the watermark,
/// never seen) is retained — the watermark no longer drops it.
#[tokio::test]
async fn socket_out_of_order_older_message_is_retained() {
    let (mut setup, ingestor) = socket_test_setup();
    drain_backfill(&mut setup.out_rx, &ingestor).await;

    let store = ingestor.store();
    // Watermark for C1 after backfill is 1712345678.000100 (the parent).
    // An unseen message at 1712345600 (older) must still land.
    assert!(
        store
            .get_item("slack-acme", "C1:1712345600.000900")
            .unwrap()
            .is_none(),
        "precondition: unseen"
    );

    setup
        .env_tx
        .send(events_envelope(
            "e-old",
            serde_json::json!({
                "type": "message",
                "channel": "C1",
                "user": "U1",
                "text": "late arrival from a socket gap",
                "ts": "1712345600.000900"
            }),
        ))
        .await
        .unwrap();

    // Full remaining budget per recv (never a fixed 2s slice).
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    collect_until(&mut setup.out_rx, deadline, |batch| {
        ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        store
            .get_item("slack-acme", "C1:1712345600.000900")
            .unwrap()
            .is_some()
    })
    .await;
    let row = store
        .get_item("slack-acme", "C1:1712345600.000900")
        .unwrap()
        .expect("older unseen message retained");
    assert!(row.body_md.contains("socket gap"));

    shutdown_setup(setup).await;
}

/// (f) S1b: every mapped message carries its conversation — channel
/// id + `#name` label, DM id + counterpart display name — and the
/// store aggregates by them (`Store::conversations`).
#[tokio::test]
async fn backfill_stores_conversation_id_and_context_label() {
    let server = FakeSlack::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // Backfill to SnapshotDone (default fixtures: D1 DM + C1 channel).
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    let store = ingestor.store();
    let rows = store_page(&ingestor, 100);
    assert!(!rows.is_empty(), "backfill produced rows");
    for row in &rows {
        let channel = row
            .native_id
            .split(':')
            .next()
            .expect("native_id is channel:ts");
        assert_eq!(
            row.conversation_id.as_deref(),
            Some(channel),
            "row {} carries its channel as conversation_id",
            row.native_id
        );
        let label = row.context_label.as_deref().expect("context_label set");
        match channel {
            "C1" => assert_eq!(label, "#eng-platform"),
            "D1" => assert_eq!(label, "Dana Chen"),
            other => panic!("unexpected channel {other} with label {label}"),
        }
    }

    // The roll-up groups both conversations with S1b labels.
    let convs = store.conversations(Some("slack-acme"), &None).unwrap();
    let ids: Vec<&str> = convs.iter().map(|c| c.conversation_id.as_str()).collect();
    assert!(ids.contains(&"C1") && ids.contains(&"D1"), "got {ids:?}");
    let c1 = convs.iter().find(|c| c.conversation_id == "C1").unwrap();
    assert_eq!(c1.label, "#eng-platform");
    let d1 = convs.iter().find(|c| c.conversation_id == "D1").unwrap();
    assert_eq!(d1.label, "Dana Chen");

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// Item 1 regression: a channel whose initial backfill truncates
/// (page 2 fails) while another channel completes must be retried
/// through the BACKFILL path on the next sync — arriving read, staged
/// snapshot semantics — NOT as unread delta entries from watermark 0
/// (which would version-bump the read rows the truncated backfill
/// already staged and flood the inbox unread). The completed channel
/// must not be refetched at all.
///
/// Slack enumeration: DMs first (D1), then channels (C1). This test
/// fails C1 page 2; D1 (B) completes on the first sync.
#[tokio::test]
async fn truncated_backfill_retries_as_read_and_completed_channel_not_refetched() {
    let a_base = 1_712_400_000.0;
    let (bulk_a, a_max) = bulk_messages(a_base, 450); // 3 pages: page 2 fails
    let fail_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), bulk_a);
    config.channels.insert("D1".into(), dm_fixture());
    config.fail_on_page = Some(2);
    config.fail_channel = Some("C1".into());
    config.fail_enabled = Some(Arc::clone(&fail_enabled));
    let requests = Arc::clone(&config.page_requests);
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // First sync: snapshot backfill. D1 completes; C1 truncates at
    // page 2 (200 newest staged, no watermark, pending mark).
    let snapshot_cursor;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "backfill stages");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { cursor, .. } => {
                snapshot_cursor = cursor;
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    let cursor = snapshot_cursor.expect("SnapshotDone cursor");
    assert_eq!(
        cursor.get_f64("channels.D1.latest"),
        Some(1_712_345_999.000_3),
        "completed channel got its watermark"
    );
    assert_eq!(
        cursor
            .get("channels.D1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(true),
        "completed channel marked done"
    );
    assert!(
        cursor.get("channels.C1.latest").is_none(),
        "truncated channel got NO watermark (advancing past the unfetched tail would skip it)"
    );
    assert_eq!(
        cursor
            .get("channels.C1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(false),
        "truncated channel marked pending-backfill"
    );

    // Staged state after the truncated backfill: newest 200 of A read,
    // the DM read, nothing unread anywhere.
    let rows = store_page(&ingestor, 500);
    let a_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.native_id.starts_with("C1:"))
        .collect();
    assert_eq!(a_rows.len(), 200, "only page 1 of A staged");
    assert!(
        rows.iter().all(|r| !r.unread()),
        "backfill history arrives read"
    );

    // Heal and refresh: A must re-enter the backfill path (bounded,
    // read) until complete; B (D1) must not be refetched.
    let requests_before_heal: usize = {
        let reqs = requests.lock().unwrap();
        reqs.iter().filter(|(ch, _, _, _)| ch == "D1").count()
    };
    assert!(requests_before_heal >= 1, "D1 fetched during backfill");
    fail_enabled.store(false, Ordering::SeqCst);
    control_tx.send(ControlMsg::Refresh).await.unwrap();

    // Collect the retry's batches until A's cursor commits with
    // latest == a_max AND backfill_done == true (the tail cursor-only
    // batch carries the final cursor value).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    collect_until(&mut out_rx, deadline, |batch| {
        assert!(batch.snapshot_id.is_none(), "retry is incremental");
        ingestor.handle(PluginOutput::Batch(batch.clone())).unwrap();
        match &batch.cursor {
            Some(cur) => {
                cursor_latest(cur, "C1") == Some(a_max)
                    && cur
                        .get("channels.C1.backfill_done")
                        .and_then(|v| v.as_bool())
                        == Some(true)
            }
            None => false,
        }
    })
    .await;

    // A now holds its full history — and it is ALL still read: the
    // retry arrived as history (staged snapshot semantics), so no
    // row was version-bumped into unread. (Before the fix this was
    // the unread flood: 450 rows unread.)
    let counts = ingestor.store().counts(None, &None).unwrap();
    assert_eq!(counts.total, 451, "450 A + 1 DM");
    assert_eq!(
        counts.unread, 0,
        "retry landed as READ history, no unread flood"
    );
    let rows = store_page(&ingestor, 500);
    let a_rows: Vec<_> = rows
        .iter()
        .filter(|r| r.native_id.starts_with("C1:"))
        .collect();
    assert_eq!(a_rows.len(), 450, "full A history present after retry");
    assert!(
        a_rows.iter().all(|r| !r.unread() && !r.source_unread),
        "every A row read (source_unread=false): {} unread rows",
        a_rows.iter().filter(|r| r.unread()).count()
    );

    // B was not BACKFILLED again during the retry: backfill requests
    // carry no `oldest` (from-scratch history), while B's ordinary
    // delta re-check carries `oldest` = B's watermark — allowed, and
    // expected. The fake records `oldest`, so count the former.
    let (d1_total_after, d1_backfill_after): (usize, usize) = {
        let reqs = requests.lock().unwrap();
        let total = reqs.iter().filter(|(ch, _, _, _)| ch == "D1").count();
        let backfill = reqs
            .iter()
            .filter(|(ch, _, _, oldest)| ch == "D1" && oldest.is_none())
            .count();
        (total, backfill)
    };
    assert_eq!(
        d1_backfill_after, requests_before_heal,
        "completed channel B must not be re-backfilled on the retry (total D1 requests: {d1_total_after})"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// Issue 12: an all-empty initial backfill stages no snapshot members,
/// so the ingestor's abandoned-snapshot guard would skip the
/// SnapshotDone and never save the cursor — every restart reran the
/// full initial snapshot. The plugin must commit the cursor mutations
/// (users cache, channel watermarks, backfill_done flags) with a
/// cursor-only incremental batch instead.
#[tokio::test]
async fn empty_backfill_persists_cursor_via_cursor_only_batch() {
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), Vec::new());
    config.channels.insert("D1".into(), Vec::new());
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // Drain until SnapshotDone, applying every batch to the ingestor.
    // A cursor-only incremental batch must arrive before/with it.
    let mut saw_cursor_only_batch = false;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                if batch.snapshot_id.is_none() && batch.items.is_empty() && batch.cursor.is_some() {
                    saw_cursor_only_batch = true;
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        saw_cursor_only_batch,
        "empty backfill must emit a cursor-only incremental batch"
    );

    // The cursor persisted through the ingestor: users cache, channel
    // watermarks (complete empty fetches set latest=now), backfill_done.
    let stored = ingestor
        .store()
        .load_cursor("slack-acme")
        .unwrap()
        .expect("cursor persisted");
    assert!(
        stored.get("channels").is_some(),
        "channels present in stored cursor"
    );
    assert!(stored.get("channels.C1.latest").is_some());
    assert!(stored.get("channels.D1.latest").is_some());
    assert_eq!(
        stored
            .get("channels.C1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        stored
            .get("channels.D1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        stored.get_str("users.U1"),
        Some("priya"),
        "users cache persisted"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // Restart with the persisted cursor: `channels` present routes past
    // the initial snapshot (no SnapshotDone this run).
    let restart_cursor = ingestor
        .store()
        .load_cursor("slack-acme")
        .unwrap()
        .expect("cursor persisted");
    let (control_tx2, control2) = tokio::sync::mpsc::channel(32);
    let (out_tx2, mut out_rx2) = tokio::sync::mpsc::channel(64);
    let secrets2: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets2.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx2 = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        restart_cursor,
        secrets2,
    );
    let plugin2 = Arc::new(SlackPlugin::new());
    let task2 = tokio::spawn(async move {
        plugin2
            .run(ctx2, control2, out_tx2)
            .await
            .expect("plugin run ok")
    });

    // The incremental poll ends with a cursor-only tail batch; seeing
    // one without any SnapshotDone proves the snapshot did not rerun.
    let mut saw_snapshot_done = false;
    let mut saw_batch = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !saw_batch {
        match tokio::time::timeout(Duration::from_secs(5), out_rx2.recv()).await {
            Ok(Some(PluginOutput::Batch(batch))) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
                saw_batch = true;
            }
            Ok(Some(PluginOutput::SnapshotDone { .. })) => {
                saw_snapshot_done = true;
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert!(saw_batch, "restart emitted an incremental batch");
    assert!(
        !saw_snapshot_done,
        "restart must not rerun the initial snapshot"
    );

    control_tx2.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task2)
        .await
        .expect("task joins")
        .expect("join ok");
}

/// Issue 12 (truncated variant): every channel's first history page
/// fails (fetch incomplete, zero items staged). The cursor must still
/// persist — with backfill_done=false and no watermark — via the
/// cursor-only batch, so a restart routes to the pending-backfill
/// retry path instead of a fresh full snapshot.
#[tokio::test]
async fn truncated_empty_backfill_persists_pending_flags() {
    let mut config = FakeConfig::default();
    config.channels.insert("C1".into(), Vec::new());
    config.channels.insert("D1".into(), Vec::new());
    config.fail_on_page = Some(1);
    let server = FakeSlack::spawn_with(config);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let secrets: Arc<dyn one_place_sdk::SecretStore> =
        Arc::new(one_place_sdk::InMemorySecretStore::default());
    secrets.set("slack-acme", "token", "xoxp-test").unwrap();
    let ctx = make_ctx(
        "slack-acme",
        &server.base_url(),
        vec![],
        one_place_sdk::Cursor::new(),
        secrets,
    );

    let plugin = Arc::new(SlackPlugin::new());
    let task = tokio::spawn(async move {
        plugin
            .run(ctx, control, out_tx)
            .await
            .expect("plugin run ok")
    });

    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    let stored = ingestor
        .store()
        .load_cursor("slack-acme")
        .unwrap()
        .expect("cursor persisted despite all-truncated backfill");
    assert_eq!(
        stored
            .get("channels.C1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(false),
        "truncated channel stays pending-backfill"
    );
    assert_eq!(
        stored
            .get("channels.D1.backfill_done")
            .and_then(|v| v.as_bool()),
        Some(false)
    );
    assert!(
        stored.get("channels.C1.latest").is_none(),
        "no watermark past an unfetched tail"
    );
    assert!(stored.get("channels").is_some());

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
