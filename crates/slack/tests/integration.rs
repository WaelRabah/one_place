//! Slack plugin integration: a fake Slack Web API on localhost drives
//! the full first part of the plan — token prompt, auth.test, identity
//! cache, channel/DM enumeration (cursor-paginated), backfill snapshot
//! with thread expansion, watermarks, then a delta poll where new
//! messages arrive unread.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::{AuthAnswer, ControlMsg, PluginOutput, SecretStore, SourcePlugin};
use one_place_slack::SlackPlugin;

struct FakeSlack {
    listener: TcpListener,
}

impl FakeSlack {
    fn spawn() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self { listener });
        let task_server = Arc::clone(&server);
        std::thread::spawn(move || task_server.serve());
        server
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.listener.local_addr().unwrap())
    }

    fn serve(&self) {
        for stream in self.listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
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
            let params: Vec<(String, String)> = query
                .split('&')
                .filter_map(|kv| {
                    kv.split_once('=')
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                })
                .collect();
            let param = |name: &str| {
                params
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.to_owned())
            };
            let types = param("types").unwrap_or_default();
            let channel = param("channel");
            let oldest = param("oldest");

            let (status, body) = self.respond(
                authorized,
                path,
                &types,
                channel.as_deref(),
                oldest.as_deref(),
                NEW_MESSAGE.load(Ordering::SeqCst),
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
                let watermark = oldest.and_then(|o| o.parse::<f64>().ok()).unwrap_or(0.0);
                let mut messages: Vec<serde_json::Value> = Vec::new();
                if channel == "C1" {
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
                // The delta filter (oldest is what we passed).
                let filtered: Vec<serde_json::Value> = messages
                    .into_iter()
                    .filter(|m| {
                        let ts: f64 = m["ts"].as_str().unwrap().parse().unwrap();
                        ts > watermark
                    })
                    .collect();
                ("200 OK", serde_json::json!({ "ok": true, "messages": filtered }).to_string())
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

static NEW_MESSAGE: AtomicBool = AtomicBool::new(false);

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

    // The server now serves one new message per conversation.
    NEW_MESSAGE.store(true, Ordering::SeqCst);

    // Refresh -> delta batch: new messages arrive UNREAD.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no delta batch");
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        let batch = match output {
            PluginOutput::Batch(batch) => batch,
            _ => continue,
        };
        assert!(batch.snapshot_id.is_none(), "delta is incremental");
        assert!(!batch.items.is_empty());
        let report = ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        assert!(report.changed > 0);
        let rows = ingestor
            .store()
            .page(&PageQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        let new_unread: Vec<_> = rows.iter().filter(|r| r.unread()).collect();
        // Each channel emits its own batch; wait for both (one DM + one
        // mention) before asserting.
        if new_unread.len() >= 2 {
            assert_eq!(new_unread.len(), 2, "one new DM + one mention");
            assert!(new_unread.iter().all(|r| r.attention), "mention + dm");
            break;
        }
    }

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
    let server = FakeSlack::spawn();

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

    // A duplicate of the backfilled parent (ts == watermark): dropped.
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

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no socket batch");
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        let batch = match output {
            PluginOutput::Batch(batch) => batch,
            _ => continue,
        };
        assert!(batch.snapshot_id.is_none(), "socket batch is incremental");
        let report = ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        if report.changed > 0 {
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
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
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
    // message (watermark advanced) nor the deleted one.
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no refresh poll");
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            if !batch.items.is_empty() {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            break;
        }
    }
    assert!(
        read_model("1712450000.000900").is_none(),
        "deleted message stays deleted after poll"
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
