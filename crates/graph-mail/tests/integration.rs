//! Graph-mail plugin integration: a fake Azure AD tenant + fake
//! Microsoft Graph on one localhost server drives the full plan —
//! device-code login, snapshot pagination, the delta-link hand-off,
//! incremental sweeps with updates and `@removed` deletions, and the
//! silent refresh-token reuse on restart.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use one_place_core::ingestor::Ingestor;
use one_place_core::store::{PageQuery, Store};
use one_place_graph_mail::GraphMailPlugin;
use one_place_sdk::auth::{Options, PluginContext};
use one_place_sdk::{ControlMsg, PluginOutput, SecretStore, SourcePlugin};

/// One fake server plays both endpoints (auth + graph) — the routes
/// don't collide and it keeps the wiring minimal. All state is
/// per-instance: tests run in parallel.
struct FakeGraph {
    listener: TcpListener,
    state: Arc<FakeState>,
}

#[derive(Default)]
struct FakeState {
    authorized: AtomicBool,
    new_mail: AtomicBool,
    removed_mail: AtomicBool,
    snapshot_hits: AtomicUsize,
}

fn mail(id: &str, subject: &str, read: bool, importance: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "subject": subject,
        "body": if id == "m3" {
            // One mail arrives as HTML: proves the in-plugin conversion
            // (step 15) end-to-end — Markdown in the read model.
            serde_json::json!({ "contentType": "html", "content": "<p>lunch at <b>12:30</b> &amp; catch up?</p>" })
        } else {
            serde_json::json!({ "contentType": "text", "content": format!("body of {id}") })
        },
        "from": { "emailAddress": { "name": "Dana Chen", "address": "dana@acme.io" } },
        "receivedDateTime": format!("2026-12-18T09:3{}:00Z", id.chars().last().unwrap()),
        "isRead": read,
        "webLink": format!("https://outlook.office.com/webmail/{id}"),
        "conversationId": "conv-1",
        "importance": importance
    })
}

impl FakeGraph {
    fn spawn() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Self {
            listener,
            state: Arc::new(FakeState::default()),
        });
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
            let mut buf = [0u8; 8192];
            let Ok(n) = stream.read(&mut buf) else {
                continue;
            };
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let first_line = request.lines().next().unwrap_or_default().to_owned();
            let authenticated = request.lines().any(|l| {
                l.to_ascii_lowercase()
                    .starts_with("authorization: bearer graph-token")
            });

            let path_query = first_line.split(' ').nth(1).unwrap_or_default();
            let (path, query) = path_query.split_once('?').unwrap_or((path_query, ""));

            let (status, body) = self.respond(authenticated, &request, path, query);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).ok();
        }
    }

    fn respond(
        &self,
        authenticated: bool,
        request: &str,
        path: &str,
        query: &str,
    ) -> (&'static str, String) {
        // --- OAuth endpoints (form posts, no bearer). ---
        if path.ends_with("/oauth2/v2.0/devicecode") {
            return (
                "200 OK",
                serde_json::json!({
                    "device_code": "dev-1",
                    "user_code": "WGXT-DLJK",
                    "verification_uri": "https://microsoft.com/devicelogin",
                    "interval": 1,
                    "expires_in": 900
                })
                .to_string(),
            );
        }
        if path.ends_with("/oauth2/v2.0/token") {
            if request.contains("grant_type=refresh_token") {
                return ("200 OK", tokens("from-refresh").to_string());
            }
            if self.state.authorized.load(Ordering::SeqCst) {
                return ("200 OK", tokens("from-device").to_string());
            }
            // OAuth-error body: shape 2.
            return (
                "400 Bad Request",
                r#"{"error":"authorization_pending"}"#.into(),
            );
        }

        // --- Graph endpoints (bearer required). ---
        if !authenticated {
            return ("401 Unauthorized", "{}".into());
        }
        if path.contains("/messages/delta") {
            if query.contains("deltaToken=latest") {
                return (
                    "200 OK",
                    serde_json::json!({
                        "value": [],
                        "@odata.deltaLink": format!("{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A2", self.base_url())
                    })
                    .to_string(),
                );
            }
            // A sweep: page A2 onwards.
            if self.state.new_mail.load(Ordering::SeqCst) {
                return (
                    "200 OK",
                    serde_json::json!({
                        "value": [mail("m4", "quarterly numbers are in", false, "normal")],
                        "@odata.deltaLink": format!("{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A3", self.base_url())
                    })
                    .to_string(),
                );
            }
            if self.state.removed_mail.load(Ordering::SeqCst) {
                return (
                    "200 OK",
                    serde_json::json!({
                        "value": [
                            { "id": "m2", "@removed": { "reason": "deleted" } }
                        ],
                        "@odata.deltaLink": format!("{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A4", self.base_url())
                    })
                    .to_string(),
                );
            }
            return (
                "200 OK",
                serde_json::json!({
                    "value": [],
                    "@odata.deltaLink": format!("{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A2", self.base_url())
                })
                .to_string(),
            );
        }
        if path.ends_with("/mailFolders/inbox/messages") {
            let hits = self.state.snapshot_hits.fetch_add(1, Ordering::SeqCst);
            if query.contains("page=2") || hits >= 1 {
                // Page 2: one more mail, end of list.
                return (
                    "200 OK",
                    serde_json::json!({
                        "value": [mail("m3", "lunch?", true, "low")],
                    })
                    .to_string(),
                );
            }
            return (
                "200 OK",
                serde_json::json!({
                    "value": [
                        mail("m1", "Q4 planning doc", true, "normal"),
                        mail("m2", "URGENT: vendor breach", false, "high")
                    ],
                    "@odata.nextLink": format!("{}/v1.0/me/mailFolders/inbox/messages?page=2", self.base_url())
                })
                .to_string(),
            );
        }
        ("404 Not Found", "{}".into())
    }
}

fn tokens(origin: &str) -> serde_json::Value {
    serde_json::json!({
        "token_type": "Bearer",
        "expires_in": 3600,
        "access_token": "graph-token",
        "refresh_token": format!("refresh-{origin}")
    })
}

fn context(server: &FakeGraph, secrets: one_place_sdk::InMemorySecretStore) -> PluginContext {
    let mut options = serde_json::Map::new();
    options.insert("tenant_id".into(), "t-tenant".into());
    options.insert("client_id".into(), "c-client".into());
    options.insert("auth_base".into(), server.base_url().into());
    options.insert("graph_base".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    options.insert("page_size".into(), 2.into());
    options.insert("max_backfill".into(), 10.into());
    PluginContext {
        instance: "work-mail".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(Arc::new(secrets), "work-mail"),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor: Default::default(),
    }
}

#[tokio::test]
async fn device_code_login_snapshot_and_delta_sync() {
    let server = FakeGraph::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let server_state = Arc::clone(&server.state);
    let plugin = Arc::new(GraphMailPlugin);
    let task = tokio::spawn(async move {
        plugin
            .run(
                context(&server, one_place_sdk::InMemorySecretStore::default()),
                control,
                out_tx,
            )
            .await
            .expect("plugin run ok")
    });

    // Device-code prompt surfaces.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no auth prompt");
        match out_rx.recv().await.expect("channel open") {
            PluginOutput::Auth { instance, prompt } => {
                assert_eq!(instance, "work-mail");
                match prompt {
                    one_place_sdk::AuthPrompt::DeviceCode { code, url } => {
                        assert_eq!(code, "WGXT-DLJK");
                        assert!(url.contains("devicelogin"));
                    }
                    other => panic!("expected device-code prompt, got {other:?}"),
                }
                break;
            }
            _ => continue,
        }
    }

    // The user finishes the login; the poll loop picks the token up.
    server_state.authorized.store(true, Ordering::SeqCst);

    // Snapshot: two pages (m1+m2, then m3), then SnapshotDone carrying
    // the delta link.
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "snapshot pages stage");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { cursor, .. } => {
                let cursor = cursor.expect("delta link committed");
                assert!(cursor.get_str("delta_link").unwrap().contains("A2"));
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    let page = |needle: &str| {
        ingestor
            .store()
            .page(&PageQuery {
                limit: 100,
                ..Default::default()
            })
            .unwrap()
            .into_iter()
            .find(|r| r.native_id == needle)
    };
    assert!(
        page("m1").is_some() && page("m3").is_some(),
        "3 mails backed up"
    );
    assert!(
        !page("m1").unwrap().unread(),
        "isRead=true arrives read (wire fields fully mapped)"
    );
    assert!(
        page("m3").unwrap().body_md.contains("**12:30** & catch up"),
        "HTML body converted to Markdown in the read model"
    );
    let urgent = page("m2").expect("urgent mail");
    assert!(urgent.unread(), "isRead=false arrives unread");
    assert!(urgent.attention, "high importance needs you");
    assert_eq!(urgent.kind, one_place_sdk::EventKind::Mail);

    // New mail arrives on the next sweep, unread and mapped.
    server_state.new_mail.store(true, Ordering::SeqCst);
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
        assert!(batch.snapshot_id.is_none(), "sweeps are incremental");
        let report = ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        if report.changed > 0 {
            break;
        }
    }
    let fresh = page("m4").expect("new mail landed");
    assert!(fresh.unread());

    // A provider-side delete becomes an explicit removal.
    server_state.new_mail.store(false, Ordering::SeqCst);
    server_state.removed_mail.store(true, Ordering::SeqCst);
    control_tx.send(ControlMsg::Refresh).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(std::time::Instant::now() < deadline, "no removal batch");
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            if page("m2").is_none() {
                break;
            }
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}

#[tokio::test]
async fn stored_refresh_token_logs_in_silently() {
    let server = FakeGraph::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);

    let secrets = one_place_sdk::InMemorySecretStore::default();
    secrets
        .set("work-mail", "refresh_token", "refresh-earlier")
        .unwrap();

    let plugin = Arc::new(GraphMailPlugin);
    let task = tokio::spawn(async move {
        plugin
            .run(context(&server, secrets), control, out_tx)
            .await
            .expect("plugin run ok")
    });

    // No auth prompt may appear: the refresh grant logs in silently
    // and the snapshot proceeds directly.
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Auth { .. } => panic!("refresh path must not prompt"),
            PluginOutput::Batch(batch) => {
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => break,
            PluginOutput::Status { .. } => continue,
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
}
