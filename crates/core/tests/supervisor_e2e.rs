//! Supervisor end-to-end: the mock plugin drives the full pipeline
//! (supervisor → ingestor → read model → AppService events), covering the
//! enable/disable lifecycle, refresh, and the auth-prompt flow.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use one_place_core::app_service::{AppService, HostEvent};
use one_place_core::config::{Config, SourceConfig};
use one_place_core::store::{PageQuery, Store};
use one_place_core::supervisor::Supervisor;
use one_place_mock::MockPlugin;
use one_place_sdk::{AuthAnswer, AuthPrompt, SyncState};

async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let ok = tokio::time::timeout(Duration::from_secs(10), async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(ok.is_ok(), "timed out waiting for {what}");
}

struct Harness {
    _dir: tempfile::TempDir,
    app: Arc<AppService>,
    supervisor: Arc<Supervisor>,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Some(&dir.path().join("t.sqlite3"))).unwrap();
        let (app, ingestor) = AppService::with_ingestor(Arc::new(store));
        let app = Arc::new(app);
        let supervisor = Supervisor::new(app.store().clone(), app.clone(), Arc::new(ingestor));
        supervisor.register("mock", Arc::new(|| Arc::new(MockPlugin)));
        let supervisor = Arc::new(supervisor);
        Self {
            _dir: dir,
            app,
            supervisor,
        }
    }

    fn config(&self, instance: &str, options: &[(&str, toml::value::Value)]) -> Config {
        let mut config = Config::default();
        config.sources.insert(
            instance.to_owned(),
            SourceConfig {
                plugin: "mock".into(),
                enabled: true,
                options: options
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            },
        );
        config
    }

    fn total(&self) -> u64 {
        self.app.counts(None, &None).unwrap().total
    }

    fn unread(&self) -> u64 {
        self.app.counts(None, &None).unwrap().unread
    }
}

#[tokio::test(start_paused = false)]
async fn snapshot_refresh_disable_reenable_lifecycle() {
    let h = Harness::new();
    let mut events = h.app.subscribe();

    // Enable -> paged snapshot lands, health goes healthy.
    h.supervisor.apply_config(&h.config("demo", &[])).await;
    wait_for("initial snapshot", || async { h.total() == 6 }).await;
    // Unread = the three items the provider reports unread (mention,
    // review, CI); items arriving already-read land read (ADR 0003).
    wait_for("unread settles", || async { h.unread() == 3 }).await;
    wait_for("healthy", || async {
        h.app
            .source_health()
            .unwrap()
            .iter()
            .any(|(i, _, s)| i == "demo" && *s == SyncState::Healthy)
    })
    .await;

    // Thread shape survived the round trip.
    let demo_items = h
        .app
        .page(&PageQuery {
            instance: Some("demo".into()),
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let root = demo_items
        .iter()
        .find(|i| i.native_id.ends_with("thread-0"))
        .expect("thread root present");
    let thread = h.app.thread_for(&root.instance, &root.native_id).unwrap();
    assert_eq!(thread.len(), 2, "thread root + reply");

    // Events flowed: at least one InboxChanged and one Health.
    let mut saw_inbox = false;
    while let Ok(event) = events.try_recv() {
        saw_inbox |= matches!(event, HostEvent::InboxChanged);
    }
    assert!(saw_inbox, "ingest events reached subscribers");

    // Refresh -> one incremental item.
    h.supervisor.refresh(Some("demo")).await;
    wait_for("refresh item", || async { h.total() == 7 }).await;

    // Disable -> health disabled, task gone, items remain.
    let mut disabled = h.config("demo", &[]);
    disabled.sources.get_mut("demo").unwrap().enabled = false;
    h.supervisor.apply_config(&disabled).await;
    wait_for("disabled", || async {
        h.supervisor.running_instances().await.is_empty()
            && h.app
                .source_health()
                .unwrap()
                .iter()
                .any(|(i, _, s)| i == "demo" && *s == SyncState::Disabled)
    })
    .await;
    assert_eq!(h.total(), 7, "disabling keeps the read model");

    // Re-enable -> run 2 snapshot replaces run 1's item set (native ids
    // differ), so the reconcile drops the old rows and writes the cursor.
    h.supervisor.apply_config(&h.config("demo", &[])).await;
    wait_for("run-2 snapshot reconciled", || async {
        // 6 fresh items, and none of run 1's refresh item remains.
        h.total() == 6
            && h.app
                .page(&PageQuery {
                    instance: Some("demo".into()),
                    limit: 100,
                    ..Default::default()
                })
                .unwrap()
                .iter()
                .all(|row| row.native_id.starts_with("run2-"))
    })
    .await;

    h.supervisor.shutdown_all().await;
}

#[tokio::test(start_paused = false)]
async fn auth_prompt_round_trips_through_control_channel() {
    let h = Harness::new();
    let mut events = h.app.subscribe();

    let config = h.config("gated", &[("require_auth", true.into())]);
    h.supervisor.apply_config(&config).await;

    // The prompt surfaces as a host event…
    let mut prompt: Option<AuthPrompt> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while prompt.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "no auth prompt surfaced"
        );
        while let Ok(event) = events.try_recv() {
            if let HostEvent::Auth {
                instance,
                prompt: p,
            } = event
            {
                assert_eq!(instance, "gated");
                prompt = Some(p);
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    match prompt.unwrap() {
        AuthPrompt::PasteSecret { label, secret_key } => {
            assert!(label.contains("mock token"));
            assert_eq!(secret_key, "token");
        }
        other => panic!("unexpected prompt: {other:?}"),
    }

    // …until the answer flows back and the snapshot proceeds.
    h.supervisor
        .answer_auth("gated", AuthAnswer::Secret("mock-secret".into()))
        .await;
    wait_for("post-auth snapshot", || async { h.total() == 6 }).await;
    let app_holder = h.app.clone();
    wait_for("healthy after auth", || {
        let app = app_holder.clone();
        async move {
            app.source_health()
                .unwrap()
                .iter()
                .any(|(i, _, s)| i == "gated" && *s == SyncState::Healthy)
        }
    })
    .await;

    h.supervisor.shutdown_all().await;
}

#[tokio::test(start_paused = false)]
async fn removing_a_source_stops_its_task_and_keeps_data() {
    let h = Harness::new();
    h.supervisor.apply_config(&h.config("ephemeral", &[])).await;
    wait_for("snapshot", || async { h.total() == 6 }).await;

    let empty = Config::default();
    h.supervisor.apply_config(&empty).await;
    wait_for("task gone", || async {
        h.supervisor.running_instances().await.is_empty()
    })
    .await;
    assert_eq!(h.total(), 6, "removal does not purge history");
    h.supervisor.shutdown_all().await;
}
