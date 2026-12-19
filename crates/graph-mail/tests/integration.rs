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
    new_sent_mail: AtomicBool,
    snapshot_hits: AtomicUsize,
    /// When set, the inbox delta endpoint 500s — used to stop a sweep
    /// mid-flight (after an earlier folder committed) so the legacy
    /// cursor regression can prove the legacy link survives.
    fail_inbox_delta: AtomicBool,
    /// Cross-folder move scenario: `m2` was moved inbox → archive, so
    /// archive's delta upserts it and inbox's delta reports @removed
    /// for it — all in one sweep round, archive ordered first.
    moved_mail: AtomicBool,
    /// "My Folder" delta gains a new mail once set — used by the
    /// spaced-folder sync test's restart round.
    new_spacey_mail: AtomicBool,
    /// Times the archive delta endpoint was queried with
    /// `$deltaToken=latest`. The legacy-archive migration test forbids
    /// any such fetch: archive must resume from the seeded legacy
    /// token, not re-anchor its position at latest (which would skip
    /// every provider change between the legacy link and now).
    archive_latest_hits: AtomicUsize,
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

fn sent_mail(id: &str, subject: &str) -> serde_json::Value {
    let mut message = mail(id, subject, true, "normal");
    message["sentDateTime"] = serde_json::json!("2026-12-17T08:15:00Z");
    message
}

/// Attachment metadata `m1` carries in the snapshot (via `$expand`)
/// and `m4` carries through the per-message fallback GET on delta.
/// The fake only embeds these when asked — mirroring real Graph.
fn with_attachments(message: &mut serde_json::Value, id: &str) {
    match id {
        "m1" => {
            message["hasAttachments"] = serde_json::json!(true);
            message["attachments"] = serde_json::json!([
                { "name": "report.pdf", "size": 123456, "contentType": "application/pdf", "isInline": false },
                { "name": "logo.png", "size": 789, "contentType": "image/png", "isInline": true }
            ]);
        }
        "m4" => {
            message["hasAttachments"] = serde_json::json!(true);
            // Delta payloads carry the flag but NO metadata (Graph's
            // verbatim follow-on pages) — the plugin's per-message
            // fallback GET must supply it.
            message["attachments"] = serde_json::json!([]);
        }
        _ => {}
    }
}

fn message_attachments(id: &str) -> Option<serde_json::Value> {
    match id {
        "m1" => Some(serde_json::json!([
            { "name": "report.pdf", "size": 123456, "contentType": "application/pdf", "isInline": false },
            { "name": "logo.png", "size": 789, "contentType": "image/png", "isInline": true }
        ])),
        "m4" => Some(serde_json::json!([
            { "name": "numbers.xlsx", "size": 54321, "contentType": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "isInline": false }
        ])),
        _ => None,
    }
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
        // Per-message attachments collection (delta fallback path).
        if let Some(id) = path
            .strip_prefix("/v1.0/me/messages/")
            .and_then(|rest| rest.strip_suffix("/attachments"))
        {
            return match message_attachments(id) {
                Some(attachments) => (
                    "200 OK",
                    serde_json::json!({ "value": attachments }).to_string(),
                ),
                None => ("404 Not Found", "{}".into()),
            };
        }
        let Some(folder) = mail_folder(path) else {
            return ("404 Not Found", "{}".into());
        };
        let folder = folder.as_str();
        if path.ends_with("/messages/delta") {
            return self.respond_delta(folder, query);
        }
        if path.ends_with("/messages") {
            return self.respond_messages(folder, query);
        }
        ("404 Not Found", "{}".into())
    }

    fn respond_delta(&self, folder: &str, query: &str) -> (&'static str, String) {
        let link = |token: &str| {
            format!(
                "{}/v1.0/me/mailFolders/{}/messages/delta?%24deltatoken={token}",
                self.base_url(),
                encode_path(folder)
            )
        };
        let latest_token = match folder {
            "inbox" => "A2",
            "sentitems" => "S2",
            "archive" => "AR2",
            "My Folder" => "MF2",
            _ => return ("404 Not Found", "{}".into()),
        };
        if query.contains("deltaToken=latest") {
            return (
                "200 OK",
                serde_json::json!({
                    "value": [],
                    "@odata.deltaLink": link(latest_token)
                })
                .to_string(),
            );
        }
        // The legacy-cursor regression flips this to simulate a
        // mid-sweep failure after an earlier folder committed.
        if folder == "inbox" && self.state.fail_inbox_delta.load(Ordering::SeqCst) {
            return ("500 Internal Server Error", "{}".into());
        }
        match folder {
            "archive" => {
                if query.contains("deltaToken=latest") {
                    self.state
                        .archive_latest_hits
                        .fetch_add(1, Ordering::SeqCst);
                }
                if self.state.moved_mail.load(Ordering::SeqCst) {
                    // m2 now lives in archive: Graph reports it as an
                    // upsert on archive's delta (plus the inbox sweep's
                    // @removed below) — the cross-folder move.
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [mail("m2", "URGENT: vendor breach", false, "high")],
                            "@odata.deltaLink": link("AR3")
                        })
                        .to_string(),
                    );
                }
                // The legacy-archive migration test seeds a cursor
                // whose top-level delta_link carries this token: only
                // a sweep that resumed from THAT link sees m5 — a
                // fresh latest-anchor (or a wrong folder borrowing
                // the link and getting an empty page) never does.
                if query.contains("deltatoken=OLD-AR1") {
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [mail("m5", "found via the archive legacy link", false, "normal")],
                            "@odata.deltaLink": link("AR4")
                        })
                        .to_string(),
                    );
                }
                (
                    "200 OK",
                    serde_json::json!({
                        "value": [],
                        "@odata.deltaLink": link("AR2")
                    })
                    .to_string(),
                )
            }
            "inbox" => {
                if self.state.moved_mail.load(Ordering::SeqCst) {
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [
                                { "id": "m2", "@removed": { "reason": "movedToFolder" } }
                            ],
                            "@odata.deltaLink": link("A5")
                        })
                        .to_string(),
                    );
                }
                if self.state.new_mail.load(Ordering::SeqCst) {
                    let mut m4 = mail("m4", "quarterly numbers are in", false, "normal");
                    with_attachments(&mut m4, "m4");
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [m4],
                            "@odata.deltaLink": link("A3")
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
                            "@odata.deltaLink": link("A4")
                        })
                        .to_string(),
                    );
                }
                (
                    "200 OK",
                    serde_json::json!({
                        "value": [],
                        "@odata.deltaLink": link("A2")
                    })
                    .to_string(),
                )
            }
            "sentitems" => {
                if self.state.new_sent_mail.load(Ordering::SeqCst) {
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [sent_mail("s2", "Re: Q4 planning doc")],
                            "@odata.deltaLink": link("S3")
                        })
                        .to_string(),
                    );
                }
                (
                    "200 OK",
                    serde_json::json!({
                        "value": [],
                        "@odata.deltaLink": link("S2")
                    })
                    .to_string(),
                )
            }
            // Custom folder with a space in its name: proves the
            // encoded path segment routes after percent-decoding, and
            // the delta link the fake hands back carries the encoded
            // segment (as real Graph does) for the next sweep round.
            "My Folder" => {
                if self.state.new_spacey_mail.load(Ordering::SeqCst) {
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [mail("f2", "spaces still sync", false, "normal")],
                            "@odata.deltaLink": link("MF3")
                        })
                        .to_string(),
                    );
                }
                (
                    "200 OK",
                    serde_json::json!({
                        "value": [],
                        "@odata.deltaLink": link("MF2")
                    })
                    .to_string(),
                )
            }
            _ => ("404 Not Found", "{}".into()),
        }
    }

    fn respond_messages(&self, folder: &str, query: &str) -> (&'static str, String) {
        // Mirror real Graph: `attachments[]` only rides along when the
        // request carried `$expand=attachments`. A missing expand in
        // the plugin's URL now fails the snapshot assertion in the
        // test — this is what un-masks the HIGH finding.
        let expand = query.contains("expand=attachments");
        let maybe_expand = |mut message: serde_json::Value| {
            if expand {
                let id = message["id"].as_str().unwrap_or_default().to_owned();
                with_attachments(&mut message, &id);
            }
            message
        };
        match folder {
            "inbox" => {
                let hits = self.state.snapshot_hits.fetch_add(1, Ordering::SeqCst);
                if query.contains("page=2") || hits >= 1 {
                    // Page 2: one more mail, end of list.
                    return (
                        "200 OK",
                        serde_json::json!({
                            "value": [maybe_expand(mail("m3", "lunch?", true, "low"))],
                        })
                        .to_string(),
                    );
                }
                (
                    "200 OK",
                    serde_json::json!({
                        "value": [
                            maybe_expand(mail("m1", "Q4 planning doc", true, "normal")),
                            maybe_expand(mail("m2", "URGENT: vendor breach", false, "high"))
                        ],
                        "@odata.nextLink": format!("{}/v1.0/me/mailFolders/inbox/messages?page=2", self.base_url())
                    })
                    .to_string(),
                )
            }
            "sentitems" => (
                "200 OK",
                serde_json::json!({
                    "value": [sent_mail("s1", "Q4 planning doc")],
                })
                .to_string(),
            ),
            // Archive starts empty in the snapshot; the cross-folder
            // move test seeds its m2 row directly and only exercises
            // the delta sweeps.
            "archive" => ("200 OK", serde_json::json!({ "value": [] }).to_string()),
            "My Folder" => (
                "200 OK",
                serde_json::json!({
                    "value": [maybe_expand(mail("f1", "hello from a spaced folder", false, "normal"))],
                })
                .to_string(),
            ),
            _ => ("404 Not Found", "{}".into()),
        }
    }
}

fn mail_folder(path: &str) -> Option<String> {
    let rest = path.split("/mailFolders/").nth(1)?;
    let folder = rest.split('/').next()?;
    (!folder.is_empty()).then(|| percent_decode(folder))
}

/// Percent-decode ONE URL path segment (`My%20Folder` -> `My Folder`),
/// mirroring the decode a real Graph front end performs before routing.
fn percent_decode(segment: &str) -> String {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode a URL path segment (what the plugin must do — and
/// real Graph echoes back in `@odata.deltaLink`): everything outside
/// RFC 3986 unreserved `A-Z a-z 0-9 - _ . ~` becomes `%XX`.
fn encode_path(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn tokens(origin: &str) -> serde_json::Value {
    serde_json::json!({
        "token_type": "Bearer",
        "expires_in": 3600,
        "access_token": "graph-token",
        "refresh_token": format!("refresh-{origin}")
    })
}

fn context_with(
    server: &FakeGraph,
    secrets: one_place_sdk::InMemorySecretStore,
    cursor: one_place_sdk::Cursor,
    folders: Option<&[&str]>,
) -> PluginContext {
    let mut options = serde_json::Map::new();
    options.insert("tenant_id".into(), "t-tenant".into());
    options.insert("client_id".into(), "c-client".into());
    options.insert("auth_base".into(), server.base_url().into());
    options.insert("graph_base".into(), server.base_url().into());
    options.insert("poll_secs".into(), 3600u64.into());
    options.insert("page_size".into(), 2.into());
    options.insert("max_backfill".into(), 10.into());
    if let Some(folders) = folders {
        options.insert("folders".into(), serde_json::json!(folders));
    }
    PluginContext {
        instance: "work-mail".into(),
        options: Options::from_map(options),
        secrets: one_place_sdk::ScopedSecretStore::new(Arc::new(secrets), "work-mail"),
        http: reqwest::Client::new(),
        loopback: Default::default(),
        cursor,
    }
}

fn context(server: &FakeGraph, secrets: one_place_sdk::InMemorySecretStore) -> PluginContext {
    context_with(server, secrets, Default::default(), None)
}

fn refresh_secrets() -> one_place_sdk::InMemorySecretStore {
    let secrets = one_place_sdk::InMemorySecretStore::default();
    secrets
        .set("work-mail", "refresh_token", "refresh-earlier")
        .unwrap();
    secrets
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
    // the per-folder delta link.
    let mut snapshot_ids = Vec::new();
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                snapshot_ids.push(batch.snapshot_id.clone().expect("snapshot pages stage"));
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                instance,
                snapshot_id,
                cursor,
            } => {
                let cursor = cursor.expect("delta link committed");
                assert!(
                    snapshot_ids.iter().all(|sid| sid == &snapshot_id),
                    "SnapshotDone id matches the staged batches"
                );
                assert!(cursor
                    .get_str("folders.inbox.delta_link")
                    .unwrap()
                    .contains("A2"));
                assert!(
                    cursor.get_str("delta_link").is_none(),
                    "legacy top-level link replaced by per-folder shape"
                );
                let report = ingestor
                    .handle(PluginOutput::SnapshotDone {
                        instance,
                        snapshot_id,
                        cursor: Some(cursor),
                    })
                    .unwrap();
                assert!(
                    report.cursor_saved,
                    "matching snapshot id lets reconcile commit the cursor"
                );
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

    // Attachments arrive through `$expand=attachments` on the snapshot
    // URL: the fake withholds metadata without it, mirroring real
    // Graph — a stripped expand fails here. Inline entries excluded.
    let m1 = page("m1").expect("m1");
    assert_eq!(
        m1.attachments,
        vec![one_place_sdk::Attachment {
            name: "report.pdf".into(),
            size_bytes: Some(123_456),
            content_type: Some("application/pdf".into()),
        }],
        "snapshot `$expand` delivers attachment metadata (inline excluded)"
    );
    assert!(page("m2").unwrap().attachments.is_empty());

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
    // Delta entries carry `hasAttachments` without metadata (Graph's
    // verbatim follow-on pages): the per-message fallback GET supplied it.
    assert_eq!(
        fresh.attachments,
        vec![one_place_sdk::Attachment {
            name: "numbers.xlsx".into(),
            size_bytes: Some(54_321),
            content_type: Some(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet".into()
            ),
        }],
        "delta fallback GET merges attachment metadata"
    );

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

#[tokio::test]
async fn multi_folder_snapshot_and_per_folder_delta_sweeps() {
    let server = FakeGraph::spawn();
    let state = Arc::clone(&server.state);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // --- First run: one snapshot across both folders. ---
    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        Default::default(),
                        Some(&["inbox", "sentitems"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut snapshot_ids = Vec::new();
    let (done_id, cursor) = loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                snapshot_ids.push(batch.snapshot_id.clone().expect("snapshot pages stage"));
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                snapshot_id,
                cursor,
                ..
            } => break (snapshot_id, cursor.expect("cursor committed")),
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert!(
        snapshot_ids.len() >= 3,
        "inbox pages + sentitems page all staged"
    );
    assert!(
        snapshot_ids.iter().all(|sid| sid == &done_id),
        "every folder's pages share the SnapshotDone id"
    );

    let inbox_link = format!(
        "{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A2",
        server.base_url()
    );
    let sent_link = format!(
        "{}/v1.0/me/mailFolders/sentitems/messages/delta?%24deltatoken=S2",
        server.base_url()
    );
    assert_eq!(
        cursor.get_str("folders.inbox.delta_link"),
        Some(inbox_link.as_str())
    );
    assert_eq!(
        cursor.get_str("folders.sentitems.delta_link"),
        Some(sent_link.as_str())
    );
    assert!(
        cursor.get_str("delta_link").is_none(),
        "legacy top-level link gone"
    );

    let report = ingestor
        .handle(PluginOutput::SnapshotDone {
            instance: "work-mail".into(),
            snapshot_id: done_id.clone(),
            cursor: Some(cursor),
        })
        .unwrap();
    assert_eq!(report.reconciled.as_deref(), Some(done_id.as_str()));
    assert!(
        report.cursor_saved,
        "matched id lets reconcile commit the cursor"
    );

    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let row = |native: &str| rows.iter().find(|r| r.native_id == native).unwrap();
    assert_eq!(row("m1").folder.as_deref(), Some("inbox"));
    assert_eq!(row("m3").folder.as_deref(), Some("inbox"));
    assert_eq!(row("s1").folder.as_deref(), Some("sentitems"));
    assert_eq!(row("s1").kind, one_place_sdk::EventKind::Mail);

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // --- Restart: the stored cursor drives per-folder delta sweeps. ---
    let stored_cursor = ingestor
        .store()
        .load_cursor("work-mail")
        .unwrap()
        .expect("cursor saved");
    state.new_mail.store(true, Ordering::SeqCst);
    state.new_sent_mail.store(true, Ordering::SeqCst);

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        stored_cursor,
                        Some(&["inbox", "sentitems"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut fresh: Vec<(String, Option<String>)> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fresh.len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "no delta batch for both folders"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(
                    batch.snapshot_id.is_none(),
                    "restart sweeps are incremental"
                );
                for item in &batch.items {
                    fresh.push((item.key.native_id.clone(), item.folder.clone()));
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("a cursor with links must delta-sweep, not snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(fresh.contains(&("m4".into(), Some("inbox".into()))));
    assert!(fresh.contains(&("s2".into(), Some("sentitems".into()))));

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert!(stored
        .get_str("folders.inbox.delta_link")
        .unwrap()
        .contains("A3"));
    assert!(stored
        .get_str("folders.sentitems.delta_link")
        .unwrap()
        .contains("S3"));
    assert!(stored.get_str("delta_link").is_none());

    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let row = |native: &str| rows.iter().find(|r| r.native_id == native).unwrap();
    assert_eq!(row("m4").folder.as_deref(), Some("inbox"));
    assert_eq!(row("s2").folder.as_deref(), Some("sentitems"));
}

#[tokio::test]
async fn legacy_cursor_migrates_and_new_folder_backfills_without_reconcile() {
    let server = FakeGraph::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // A pre-existing item the new folder's backfill does not return:
    // incremental backfill must not reconcile it away.
    let mut keep = one_place_sdk::Item::new(
        one_place_sdk::ItemKey::new("work-mail", "keep"),
        one_place_sdk::EventKind::Mail,
    );
    keep.title = "keep me".into();
    keep.occurred_at = "2026-12-18T09:00:00Z".parse().unwrap();
    ingestor
        .handle(PluginOutput::Batch(
            one_place_sdk::SyncBatch::new("work-mail", None, vec![keep], vec![], None).unwrap(),
        ))
        .unwrap();

    // Legacy single-folder cursor: top-level delta_link for inbox.
    let mut cursor = one_place_sdk::Cursor::new();
    cursor.set(
        "delta_link",
        format!(
            "{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A2",
            server.base_url()
        ),
    );

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        cursor,
                        Some(&["inbox", "sentitems"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut items = Vec::new();
    let mut migrated = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !migrated {
        assert!(std::time::Instant::now() < deadline, "no migration batches");
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_none(), "migration path is incremental");
                if let Some(cursor) = &batch.cursor {
                    migrated = cursor.get_str("folders.sentitems.delta_link").is_some();
                }
                for item in &batch.items {
                    items.push((item.key.native_id.clone(), item.folder.clone()));
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("legacy cursor must not trigger a full snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(items.contains(&("s1".to_owned(), Some("sentitems".to_owned()))));

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert!(stored
        .get_str("folders.inbox.delta_link")
        .unwrap()
        .contains("A2"));
    assert!(stored
        .get_str("folders.sentitems.delta_link")
        .unwrap()
        .contains("S2"));
    assert!(
        stored.get_str("delta_link").is_none(),
        "legacy link removed on write"
    );
    assert_eq!(
        stored.get_str("legacy_folder"),
        Some("inbox"),
        "owner resolved from the link URL is recorded in the cursor"
    );
    assert!(
        ingestor
            .store()
            .get_item("work-mail", "keep")
            .unwrap()
            .is_some(),
        "incremental backfill never reconciles/deletes"
    );
}

/// Regression (review HIGH): with folders=[sentitems, inbox] and a
/// legacy-only cursor, the link-less sentitems folder commits first.
/// The legacy top-level `delta_link` must survive that commit — if the
/// inbox sweep then fails, restart must resume inbox from the legacy
/// link instead of silently skipping every change since it.
#[tokio::test]
async fn legacy_link_survives_earlier_folder_commit_before_inbox_sweeps() {
    let server = FakeGraph::spawn();
    let state = Arc::clone(&server.state);
    // Fail the inbox delta: the sweep errors after sentitems committed.
    state.fail_inbox_delta.store(true, Ordering::SeqCst);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    let legacy_link = format!(
        "{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=LEGACY-A1",
        server.base_url()
    );
    let mut cursor = one_place_sdk::Cursor::new();
    cursor.set("delta_link", legacy_link.clone());

    let (_control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            // No expect: the failing inbox sweep propagates out of
            // run() — that IS the crash stand-in.
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        cursor,
                        Some(&["sentitems", "inbox"]),
                    ),
                    control,
                    out_tx,
                )
                .await
        })
    };

    // sentitems (link-less, first in order) backfills + commits its
    // latest link while the inbox sweep is failing. Consume until the
    // sentitems commit lands in the ingestor.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut committed: Option<one_place_sdk::Cursor> = None;
    while committed.is_none() {
        assert!(std::time::Instant::now() < deadline, "no sentitems commit");
        let output = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        if let PluginOutput::Batch(batch) = output {
            if let Some(c) = batch.cursor.clone() {
                if c.get_str("folders.sentitems.delta_link").is_some() {
                    committed = Some(c);
                }
            }
            ingestor.handle(PluginOutput::Batch(batch)).unwrap();
        }
    }
    let persisted = committed.expect("sentitems commit captured");

    // The bug: this commit used to delete the legacy top-level link,
    // losing the inbox delta position before inbox ever swept.
    assert_eq!(
        persisted.get_str("delta_link"),
        Some(legacy_link.as_str()),
        "legacy inbox link survives the earlier folder's commit"
    );
    assert!(persisted
        .get_str("folders.sentitems.delta_link")
        .unwrap()
        .contains("S2"));

    // The failing inbox sweep ends the initial run with the transport
    // error (the crash stand-in) — no shutdown needed.
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");
    assert!(result.is_err(), "inbox 500 ends the run: {result:?}");

    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert_eq!(
        stored.get_str("delta_link"),
        Some(legacy_link.as_str()),
        "persisted cursor still carries the legacy inbox position"
    );

    // Restart healthy: inbox must resume from the legacy link (a delta
    // sweep, not a backfill-anchored-at-latest that would skip the
    // item knowledge between LEGACY-A1 and now), and only then is the
    // legacy key dropped.
    state.fail_inbox_delta.store(false, Ordering::SeqCst);
    state.new_mail.store(true, Ordering::SeqCst);

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        stored,
                        Some(&["sentitems", "inbox"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut saw_new_inbox = false;
    let mut migrated = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !(saw_new_inbox && migrated) {
        assert!(
            std::time::Instant::now() < deadline,
            "no resumed inbox delta batch"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                if batch
                    .items
                    .iter()
                    .any(|i| i.key.native_id == "m4" && i.folder.as_deref() == Some("inbox"))
                {
                    saw_new_inbox = true;
                }
                if let Some(c) = &batch.cursor {
                    migrated = c.get_str("folders.inbox.delta_link").is_some()
                        && c.get("delta_link").is_none();
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("legacy link must resume via delta, not a fresh snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert!(
        stored
            .get_str("folders.inbox.delta_link")
            .unwrap()
            .contains("A3"),
        "inbox resumed from legacy and advanced its own link"
    );
    assert!(
        stored.get_str("delta_link").is_none(),
        "legacy key dropped only after the legacy folder committed"
    );
    assert_eq!(
        stored.get_str("legacy_folder"),
        Some("inbox"),
        "the owner marker persists after the link itself migrated"
    );
}

/// Regression (review): a message moved inbox → archive appears as an
/// upsert on archive's delta and an `@removed` on inbox's delta in the
/// same round. Folders are configured `[archive, inbox]`, so archive
/// upserts `folder=archive` FIRST and inbox's tombstone lands second —
/// it must not delete the just-moved row. The inbox removal is scoped
/// to the inbox folder, and the stored row now lives in archive.
#[tokio::test]
async fn cross_folder_move_survives_later_folder_removal() {
    let server = FakeGraph::spawn();
    let state = Arc::clone(&server.state);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // Seed: m2 is in inbox (as the snapshot left it), both folders have
    // delta links, so the run goes straight to delta sweeps.
    let mut m2 = one_place_sdk::Item::new(
        one_place_sdk::ItemKey::new("work-mail", "m2"),
        one_place_sdk::EventKind::Mail,
    );
    m2.title = "URGENT: vendor breach".into();
    m2.folder = Some("inbox".into());
    m2.occurred_at = "2026-12-18T09:32:00Z".parse().unwrap();
    ingestor
        .handle(PluginOutput::Batch(
            one_place_sdk::SyncBatch::new("work-mail", None, vec![m2], vec![], None).unwrap(),
        ))
        .unwrap();

    let mut cursor = one_place_sdk::Cursor::new();
    cursor.set(
        "folders.archive.delta_link",
        format!(
            "{}/v1.0/me/mailFolders/archive/messages/delta?%24deltatoken=AR2",
            server.base_url()
        ),
    );
    cursor.set(
        "folders.inbox.delta_link",
        format!(
            "{}/v1.0/me/mailFolders/inbox/messages/delta?%24deltatoken=A2",
            server.base_url()
        ),
    );

    // The move happens now; archive is ordered FIRST so its upsert
    // commits before inbox's @removed tombstone is even fetched.
    state.moved_mail.store(true, Ordering::SeqCst);

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        cursor,
                        Some(&["archive", "inbox"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    // Both folder sweeps emit a batch (archive upsert, inbox removal);
    // drain until both folders' cursors have advanced, applying every
    // batch through the real ingestor in order.
    let mut migrated = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !migrated {
        assert!(
            std::time::Instant::now() < deadline,
            "no cross-folder sweep batches"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                if let Some(c) = &batch.cursor {
                    migrated = c
                        .get_str("folders.archive.delta_link")
                        .is_some_and(|l| l.contains("AR3"))
                        && c.get_str("folders.inbox.delta_link")
                            .is_some_and(|l| l.contains("A5"));
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("seeded links must delta-sweep, not snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // The moved message survived BOTH sweeps, under its new folder.
    let row = ingestor
        .store()
        .get_item("work-mail", "m2")
        .unwrap()
        .expect("moved message must survive the inbox @removed");
    assert_eq!(row.folder.as_deref(), Some("archive"));
}

/// A configured folder with a space in its name syncs end to end: the
/// plugin percent-encodes the path segment in every Graph URL, the
/// fake routes it after decoding (as real Graph does), and the raw
/// name still keys the cursor and stamps `item.folder`.
#[tokio::test]
async fn syncs_folder_with_space_in_its_name() {
    let server = FakeGraph::spawn();
    let state = Arc::clone(&server.state);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // --- First run: snapshot the spaced folder. ---
    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        Default::default(),
                        Some(&["My Folder"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut done = None;
    let mut cursor = None;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "first run stages a snapshot");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                snapshot_id,
                cursor: committed,
                ..
            } => {
                done = Some(snapshot_id);
                cursor = committed;
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    let cursor = cursor.expect("cursor committed");
    let link = cursor
        .get_str("folders.My Folder.delta_link")
        .expect("cursor keys the RAW folder name");
    assert!(
        link.contains("/mailFolders/My%20Folder/messages/delta"),
        "the fake (like real Graph) hands back an encoded segment: {link}"
    );
    let report = ingestor
        .handle(PluginOutput::SnapshotDone {
            instance: "work-mail".into(),
            snapshot_id: done.unwrap(),
            cursor: Some(cursor),
        })
        .unwrap();
    assert!(report.cursor_saved, "snapshot reconciles and commits");

    let rows = ingestor
        .store()
        .page(&PageQuery {
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let f1 = rows.iter().find(|r| r.native_id == "f1").expect("f1 row");
    assert_eq!(
        f1.folder.as_deref(),
        Some("My Folder"),
        "stored item.folder keeps the RAW name"
    );
    assert!(f1.unread());

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // --- Restart: the stored cursor (encoded segment in the link)
    // drives a delta sweep that must still route to the folder. ---
    let stored_cursor = ingestor
        .store()
        .load_cursor("work-mail")
        .unwrap()
        .expect("cursor saved");
    state.new_spacey_mail.store(true, Ordering::SeqCst);

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        stored_cursor,
                        Some(&["My Folder"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut swept = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !swept {
        assert!(
            std::time::Instant::now() < deadline,
            "no spaced-folder delta batch"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_none(), "restart sweeps incrementally");
                swept = batch.items.iter().any(|i| i.key.native_id == "f2");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("a cursor with a link must delta-sweep, not snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    let f2 = ingestor
        .store()
        .get_item("work-mail", "f2")
        .unwrap()
        .expect("delta mail landed");
    assert_eq!(f2.folder.as_deref(), Some("My Folder"));
    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert!(
        stored
            .get_str("folders.My Folder.delta_link")
            .unwrap()
            .contains("MF3"),
        "the swept link commits under the raw cursor key"
    );
}

/// Regression (review finding 2, plugin side): a legacy single-folder
/// cursor whose top-level `delta_link` walks `/mailFolders/archive/`
/// must migrate to ARCHIVE after the config switched to
/// folders=[inbox, archive] with the `folder` line deleted. The old
/// code defaulted the legacy folder to "inbox", so archive's position
/// was reset by an inbox-anchored backfill and the top-level link was
/// handed to (or kept forever for) the wrong folder.
#[tokio::test]
async fn legacy_archive_link_migrates_to_archive_not_inbox() {
    let server = FakeGraph::spawn();
    let state = Arc::clone(&server.state);

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // Legacy single-folder cursor: top-level delta_link for ARCHIVE.
    let mut cursor = one_place_sdk::Cursor::new();
    cursor.set(
        "delta_link",
        format!(
            "{}/v1.0/me/mailFolders/archive/messages/delta?%24deltatoken=OLD-AR1",
            server.base_url()
        ),
    );

    // folders switched, `folder` option deleted (context_with never
    // sets one) — simulating `folder = "archive"` removed after the
    // upgrade to the `folders` list.
    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        cursor,
                        Some(&["inbox", "archive"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    // inbox (link-less) backfills + anchors its own latest link, then
    // archive sweeps from the LEGACY link: only that token serves m5.
    let mut saw_archive_legacy_mail = false;
    let mut migrated = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !migrated {
        assert!(
            std::time::Instant::now() < deadline,
            "no legacy-archive migration batches"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_none(), "migration path is incremental");
                if batch
                    .items
                    .iter()
                    .any(|i| i.key.native_id == "m5" && i.folder.as_deref() == Some("archive"))
                {
                    saw_archive_legacy_mail = true;
                }
                if let Some(c) = &batch.cursor {
                    migrated = c
                        .get_str("folders.archive.delta_link")
                        .is_some_and(|l| l.contains("AR4"))
                        && c.get_str("folders.inbox.delta_link").is_some();
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("legacy cursor must not trigger a full snapshot")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        saw_archive_legacy_mail,
        "archive swept its legacy delta (m5 only arrives for OLD-AR1), \
         not a fresh backfill anchored at latest"
    );

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // Archive never re-anchored: no `$deltaToken=latest` fetch for it.
    assert_eq!(
        state.archive_latest_hits.load(Ordering::SeqCst),
        0,
        "archive resumed from the legacy link, not a latest anchor"
    );

    // The stored cursor: both folders own their links, the legacy
    // top-level key is gone (only the archive owner's write removes
    // it), and the owner marker records archive for the host.
    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    let archive_link = stored
        .get_str("folders.archive.delta_link")
        .expect("archive committed its swept link");
    assert!(archive_link.contains("AR4"), "{archive_link}");
    let inbox_link = stored
        .get_str("folders.inbox.delta_link")
        .expect("inbox backfilled and anchored its own link");
    assert!(inbox_link.contains("A2"), "{inbox_link}");
    assert!(
        inbox_link.contains("/mailFolders/inbox/"),
        "inbox walks its own link — archive's legacy link is not handed \
         to inbox: {inbox_link}"
    );
    assert!(!inbox_link.contains("OLD-AR1"));
    assert_eq!(
        stored.get_str("legacy_folder"),
        Some("archive"),
        "the legacy owner is recorded in the cursor"
    );
    assert!(
        stored.get_str("delta_link").is_none(),
        "legacy top-level link migrated away"
    );

    // The legacy delta's mail landed under archive.
    let m5 = ingestor
        .store()
        .get_item("work-mail", "m5")
        .unwrap()
        .expect("legacy archive delta mail landed");
    assert_eq!(m5.folder.as_deref(), Some("archive"));
}

/// Regression (review finding 6): removing a folder from `folders`
/// orphans its `folders.<x>.delta_link` cursor key — `folder_list()`
/// never returns it again, so nothing sweeps or removes the key. On
/// restart with the folder gone from config, the plugin must prune
/// the key (riding the next cursor-carrying batch) while its
/// previously synced rows are intentionally RETAINED: deleting
/// user-visible mail on a config edit is the plugin's call to
/// refuse — the rows stay visible under Mail / All folders / the
/// folder rail, just no longer updated or deleted.
#[tokio::test]
async fn removing_folder_prunes_cursor_key_and_retains_rows() {
    let server = FakeGraph::spawn();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
    let ingestor = Ingestor::new(Arc::new(store));

    // --- First run: snapshot [inbox, sentitems] so both folders have
    // item rows and per-folder delta links in the cursor. ---
    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(
                        &server,
                        refresh_secrets(),
                        Default::default(),
                        Some(&["inbox", "sentitems"]),
                    ),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    let mut done_id = None;
    let mut committed = None;
    loop {
        let output = tokio::time::timeout(Duration::from_secs(5), out_rx.recv())
            .await
            .expect("next output")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_some(), "first run stages a snapshot");
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone {
                snapshot_id,
                cursor,
                ..
            } => {
                done_id = Some(snapshot_id);
                committed = cursor;
                break;
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }
    let cursor = committed.expect("cursor committed");
    assert!(cursor.get_str("folders.inbox.delta_link").is_some());
    assert!(
        cursor
            .get_str("folders.sentitems.delta_link")
            .is_some_and(|l| l.contains("S2")),
        "both folder links exist before the config edit: {:?}",
        cursor.to_json()
    );
    let report = ingestor
        .handle(PluginOutput::SnapshotDone {
            instance: "work-mail".into(),
            snapshot_id: done_id.unwrap(),
            cursor: Some(cursor),
        })
        .unwrap();
    assert!(report.cursor_saved, "snapshot reconciles and commits");

    // The sentitems mail is on disk (s1) under its folder.
    let s1 = ingestor
        .store()
        .get_item("work-mail", "s1")
        .unwrap()
        .expect("sentitems mail synced");
    assert_eq!(s1.folder.as_deref(), Some("sentitems"));

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // --- Restart with sentitems REMOVED from the config. ---
    let stored_cursor = ingestor
        .store()
        .load_cursor("work-mail")
        .unwrap()
        .expect("cursor saved");

    let (control_tx, control) = tokio::sync::mpsc::channel(32);
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let plugin = Arc::new(GraphMailPlugin);
    let task = {
        let server = Arc::clone(&server);
        tokio::spawn(async move {
            plugin
                .run(
                    context_with(&server, refresh_secrets(), stored_cursor, Some(&["inbox"])),
                    control,
                    out_tx,
                )
                .await
                .expect("plugin run ok")
        })
    };

    // The pruned key rides the first cursor-carrying batch: the
    // inbox sweep (its link survives) commits a cursor with no
    // sentitems entry.
    let mut pruned = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !pruned {
        assert!(
            std::time::Instant::now() < deadline,
            "no post-restart cursor batch"
        );
        let output = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
            .await
            .expect("output within timeout")
            .expect("channel open");
        match output {
            PluginOutput::Batch(batch) => {
                assert!(batch.snapshot_id.is_none(), "inbox still sweeps its link");
                if let Some(c) = &batch.cursor {
                    pruned = c.get("folders.sentitems").is_none()
                        && c.get_str("folders.inbox.delta_link").is_some();
                }
                ingestor.handle(PluginOutput::Batch(batch)).unwrap();
            }
            PluginOutput::SnapshotDone { .. } => {
                panic!("inbox has a link; only the unconfigured key was pruned")
            }
            PluginOutput::Status { .. } => continue,
            other => panic!("unexpected: {other:?}"),
        }
    }

    control_tx.send(ControlMsg::Shutdown).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("task joins")
        .expect("join ok");

    // The persisted cursor: sentitems gone, inbox kept.
    let stored = ingestor.store().load_cursor("work-mail").unwrap().unwrap();
    assert!(
        stored.get("folders.sentitems").is_none(),
        "the orphaned sentitems cursor key is pruned: {:?}",
        stored.to_json()
    );
    assert!(
        stored
            .get_str("folders.inbox.delta_link")
            .is_some_and(|l| l.contains("A2")),
        "the still-configured inbox keeps its link"
    );

    // Documented retention: the orphaned rows are NOT deleted; they
    // stay visible under Mail / All folders / the folder rail, just
    // no longer updated or deleted by syncs.
    let s1 = ingestor
        .store()
        .get_item("work-mail", "s1")
        .unwrap()
        .expect("previously synced sentitems rows are retained");
    assert_eq!(
        s1.folder.as_deref(),
        Some("sentitems"),
        "retained rows keep their folder"
    );
}
