//! PluginSupervisor: one task per configured source instance, reconciled
//! against configuration without an app restart.
//!
//! Lifecycle rules (plan rev 3):
//! - Enable/disable/add/remove/reconfigure an instance => start or stop
//!   its task. Items and triage always survive; the read model is the
//!   single truth, tasks merely feed it.
//! - Every task (re)start calls `Store::discard_staging(instance)`, so an
//!   abandoned snapshot can never gate a later reconcile.
//! - Plugin task failures back off (5s doubling to 5 min, honoring
//!   `PluginError::RateLimit::retry_after`) and restart with a fresh
//!   plugin instance until the source is disabled.
//! - Outputs are applied by the ingestor on the blocking pool (SQLite is
//!   sync) and reported to the app via `AppService` events.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use one_place_sdk::{
    AuthAnswer, AuthPrompt, ControlMsg, Options, PluginContext, PluginOutput, SourcePlugin,
    SyncState,
};
use tokio::sync::mpsc;

use crate::app_service::AppService;
use crate::config::{Config, SourceConfig};
use crate::store::Store;
use crate::{auth::AuthCoordinator, ingestor::Ingestor};

/// Builds a fresh plugin instance; factories exist so a supervisor
/// restart can construct a clean plugin (plugins may hold mutable state).
pub type PluginFactory = Arc<dyn Fn() -> Arc<dyn SourcePlugin> + Send + Sync>;

const CONTROL_CAPACITY: usize = 32;
const OUTPUT_CAPACITY: usize = 64;
const INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(4);

pub struct Supervisor {
    inner: Arc<Inner>,
    /// Registry of plugin factories by config id, filled at composition
    /// time and read on every config application.
    registry: std::sync::Mutex<HashMap<String, PluginFactory>>,
}

struct Inner {
    store: Arc<Store>,
    ingestor: Arc<Ingestor>,
    app: Arc<AppService>,
    http: reqwest::Client,
    secrets: Arc<dyn one_place_sdk::SecretStore>,
    coordinator: AuthCoordinator,
    tasks: tokio::sync::Mutex<HashMap<String, InstanceHandle>>,
}

#[derive(Debug)]
struct InstanceHandle {
    control: mpsc::Sender<ControlMsg>,
    handle: tokio::task::JoinHandle<()>,
    /// The plugin id this task runs; a config change to it restarts.
    plugin: String,
}

impl Supervisor {
    /// Compose the supervisor over an app service + ingestor pair built
    /// from the same store.
    pub fn new(store: Arc<Store>, app: Arc<AppService>, ingestor: Arc<Ingestor>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                ingestor,
                app,
                http: reqwest::Client::new(),
                secrets: Arc::new(one_place_sdk::InMemorySecretStore::default()),
                coordinator: AuthCoordinator::new(),
                tasks: tokio::sync::Mutex::new(HashMap::new()),
            }),
            registry: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Use the OS keychain for secrets (production posture, step 16).
    pub fn with_keychain(mut self) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("supervisor not yet shared")
            .secrets = Arc::new(one_place_sdk::KeychainStore::new());
        self
    }

    /// Provide a secret store (tests inject an in-memory one preloaded
    /// with tokens; the app uses the keychain).
    pub fn with_secret_store(mut self, store: Arc<dyn one_place_sdk::SecretStore>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("supervisor not yet shared")
            .secrets = store;
        self
    }

    pub fn register(&self, plugin_id: &str, factory: PluginFactory) -> &Self {
        self.registry
            .lock()
            .expect("registry poisoned")
            .insert(plugin_id.to_owned(), factory);
        self
    }

    /// Reconcile running tasks with a config. Idempotent.
    pub async fn apply_config(&self, config: &Config) {
        let mut tasks = self.inner.tasks.lock().await;

        // Stop instances that were removed from the config.
        let configured: Vec<String> = config.sources.keys().cloned().collect();
        for instance in tasks.keys().cloned().collect::<Vec<_>>() {
            if !configured.contains(&instance) {
                if let Some(task) = tasks.remove(&instance) {
                    stop_instance(&self.inner, &instance, task).await;
                }
            }
        }

        for (instance, source) in &config.sources {
            if !source.enabled {
                if let Some(task) = tasks.remove(instance) {
                    stop_instance(&self.inner, instance, task).await;
                }
                self.set_health(instance, SyncState::Disabled, None).await;
                continue;
            }
            let Some(factory) = self
                .registry
                .lock()
                .expect("registry poisoned")
                .get(&source.plugin)
                .cloned()
            else {
                tracing::warn!(instance, plugin = %source.plugin, "no plugin registered");
                self.set_health(
                    instance,
                    SyncState::Disabled,
                    Some(format!("unknown plugin `{}`", source.plugin)),
                )
                .await;
                continue;
            };
            // A running instance is restarted if its plugin id changed;
            // otherwise a Refresh nudges it to pick up option changes.
            // (v1 keeps option changes effective on next restart; the
            // config write path in step 16 restarts instances for us.)
            let conflicts = tasks
                .get(instance)
                .map(|t| t.running_plugin_mismatch(source))
                .unwrap_or(false);
            if conflicts {
                if let Some(task) = tasks.remove(instance) {
                    stop_instance(&self.inner, instance, task).await;
                }
            }
            if !tasks.contains_key(instance) {
                let handle = self.spawn_instance(instance, factory, source).await;
                tasks.insert(instance.clone(), handle);
            }
        }
        self.inner.app.notify_sources_changed();
    }

    async fn spawn_instance(
        &self,
        instance: &str,
        factory: PluginFactory,
        source: &SourceConfig,
    ) -> InstanceHandle {
        let inner = Arc::clone(&self.inner);

        // Every task (re)start sweeps abandoned staging for this
        // instance — the reviewed hygiene rule.
        if let Err(e) = inner.store.discard_staging(instance) {
            tracing::warn!(instance, error = %e, "staging sweep failed");
        }
        let _ = inner
            .store
            .upsert_source(instance, &source.plugin)
            .map_err(|e| tracing::warn!(instance, error = %e, "source upsert failed"));

        let (instance_control_tx, instance_control_rx) = mpsc::channel(CONTROL_CAPACITY);

        let mut loopback = one_place_sdk::LoopbackConfig::default();
        let options = Options::from_toml(&source.options);
        if AuthCoordinator::wants_loopback(&options) {
            match inner.coordinator.open(instance, &loopback).await {
                Ok(resolved) => loopback = resolved,
                Err(e) => tracing::warn!(instance, error = %e, "loopback bind failed"),
            }
        }
        // Cursor loaded once at start; plugins keep it in memory after.
        let cursor = inner
            .store
            .load_cursor(instance)
            .ok()
            .flatten()
            .unwrap_or_default();

        let ctx = PluginContext {
            instance: instance.to_owned(),
            options,
            secrets: one_place_sdk::ScopedSecretStore::new(
                Arc::clone(&inner.secrets),
                instance.to_owned(),
            ),
            http: inner.http.clone(),
            loopback,
            cursor,
        };

        let handle = tokio::spawn(run_instance(inner, factory, ctx, instance_control_rx));
        InstanceHandle {
            control: instance_control_tx,
            handle,
            plugin: source.plugin.clone(),
        }
    }

    /// Ask one instance (or all) to sync now.
    pub async fn refresh(&self, instance: Option<&str>) {
        let tasks = self.inner.tasks.lock().await;
        let targets: Vec<mpsc::Sender<ControlMsg>> = match instance {
            Some(instance) => tasks
                .get(instance)
                .map(|t| vec![t.control.clone()])
                .unwrap_or_default(),
            None => tasks.values().map(|t| t.control.clone()).collect(),
        };
        for control in targets {
            let _ = control.send(ControlMsg::Refresh).await;
        }
    }

    /// Route a user's answer to a pending `AuthPrompt`.
    pub async fn answer_auth(&self, instance: &str, answer: AuthAnswer) {
        let tasks = self.inner.tasks.lock().await;
        if let Some(task) = tasks.get(instance) {
            let _ = task.control.send(ControlMsg::AuthAnswer(answer)).await;
        }
    }

    /// Ask an instance's loopback to hand back the pending redirect (used
    /// by the app loop when a session closes outside plugin visibility).
    pub fn take_pending_redirect(
        &self,
        instance: &str,
    ) -> crate::auth::Result<tokio::sync::oneshot::Receiver<String>> {
        self.inner.coordinator.take_pending(instance)
    }

    pub async fn shutdown_all(&self) {
        let mut tasks = self.inner.tasks.lock().await;
        for (instance, task) in tasks.drain() {
            stop_instance(&self.inner, &instance, task).await;
        }
        self.inner.app.notify_sources_changed();
    }

    /// Instances currently running (for the rail).
    pub async fn running_instances(&self) -> Vec<String> {
        self.inner.tasks.lock().await.keys().cloned().collect()
    }

    async fn set_health(&self, instance: &str, state: SyncState, detail: Option<String>) {
        set_health(Arc::clone(&self.inner), instance, state, detail).await;
    }
}

impl InstanceHandle {
    fn running_plugin_mismatch(&self, source: &SourceConfig) -> bool {
        self.plugin != source.plugin
    }
}

async fn stop_instance(inner: &Inner, instance: &str, task: InstanceHandle) {
    let _ = task.control.send(ControlMsg::Shutdown).await;
    match tokio::time::timeout(SHUTDOWN_GRACE, task.handle).await {
        Ok(_) => {}
        Err(_elapsed) => {
            tracing::warn!(instance, "graceful shutdown timed out; aborting");
        }
    }
    // Sweep on abort too (the same hygiene rule).
    if let Err(e) = inner.store.discard_staging(instance) {
        tracing::warn!(instance, error = %e, "staging sweep after stop failed");
    }
    if let Err(e) = inner
        .store
        .set_source_health(instance, SyncState::Disabled, None)
    {
        tracing::warn!(instance, error = %e, "health update failed");
    }
    inner.app.notify_health(instance, SyncState::Disabled);
}

/// The per-instance supervision loop: owns the plugin attempts and
/// forwards everything between control, outputs, and the ingestor.
async fn run_instance(
    inner: Arc<Inner>,
    factory: PluginFactory,
    ctx: PluginContext,
    mut instance_control: mpsc::Receiver<ControlMsg>,
) {
    let instance = ctx.instance.clone();
    let mut backoff = INITIAL_BACKOFF;
    set_health(inner.clone(), &instance, SyncState::Syncing, None).await;

    loop {
        let plugin = factory();
        let (attempt_control_tx, attempt_control_rx) = mpsc::channel(CONTROL_CAPACITY);
        let (out_tx, mut out_rx) = mpsc::channel(OUTPUT_CAPACITY);

        let plugin_task = {
            let ctx = ctx.clone();
            tokio::spawn(async move { plugin.run(ctx, attempt_control_rx, out_tx).await })
        };

        let mut shutting_down = false;

        loop {
            tokio::select! {
                out = out_rx.recv() => {
                    let Some(output) = out else { break };
                    handle_output(Arc::clone(&inner), output).await;
                }
                msg = instance_control.recv() => {
                    match msg {
                        Some(ControlMsg::Shutdown) => {
                            shutting_down = true;
                            let _ = attempt_control_tx.send(ControlMsg::Shutdown).await;
                            // Give the plugin its grace to flush outputs.
                            let _ = tokio::time::timeout(
                                SHUTDOWN_GRACE,
                                out_rx.recv(),
                            ).await;
                            break;
                        }
                        Some(msg) => {
                            if attempt_control_tx.send(msg).await.is_err() {
                                // Plugin stopped draining control: it is
                                // winding down; outputs decide the rest.
                                continue;
                            }
                        }
                        None => { shutting_down = true; break; }
                    }
                }
            }
        }

        let result = plugin_task.await;
        if shutting_down {
            tracing::info!(instance, "instance task stopped");
            return;
        }

        let mut retry_after = None;
        match result {
            Ok(Ok(())) => {
                tracing::info!(instance, "plugin exited on its own; restarting");
            }
            Ok(Err(e)) => {
                tracing::warn!(instance, error = %e, "plugin failed; backing off");
                if let one_place_sdk::PluginError::RateLimit {
                    retry_after: Some(ra),
                } = e
                {
                    retry_after = Some(ra);
                }
            }
            Err(join) => {
                tracing::warn!(instance, error = %join, "plugin task join failed");
            }
        }

        // Backoff, then a fresh plugin attempt.
        set_health(
            inner.clone(),
            &instance,
            SyncState::Backoff,
            Some("sync error; retrying".into()),
        )
        .await;
        let wait = retry_after
            .map(|ra| ra.max(INITIAL_BACKOFF))
            .unwrap_or(backoff);
        tokio::time::sleep(wait).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
        set_health(inner.clone(), &instance, SyncState::Syncing, None).await;
    }
}

async fn handle_output(inner: Arc<Inner>, output: PluginOutput) {
    match output {
        PluginOutput::Status { instance, status } => {
            let state = status.state;
            let detail = status.detail;
            set_health(inner.clone(), &instance, state, detail).await;
        }
        PluginOutput::Auth { instance, prompt } => {
            if let AuthPrompt::AuthorizeUrl { url } = &prompt {
                crate::auth::open_browser(url);
            }
            inner.app.notify_auth(&instance, prompt);
        }
        other => {
            // Read-model write: blocking pool, then notify.
            let report = {
                let ingestor = Arc::clone(&inner.ingestor);
                let res = tokio::task::spawn_blocking(move || ingestor.handle(other))
                    .await
                    .unwrap_or_else(|e| Err(crate::store::Error::BadValue(e.to_string())));
                match res {
                    Ok(report) => report,
                    Err(e) => {
                        tracing::error!(error = %e, "ingest failed");
                        return;
                    }
                }
            };
            inner.app.notify_ingest(&report);
        }
    }
}

async fn set_health(inner: Arc<Inner>, instance: &str, state: SyncState, detail: Option<String>) {
    let store = Arc::clone(&inner.store);
    let inst = instance.to_owned();
    let res = tokio::task::spawn_blocking(move || {
        store.set_source_health(&inst, state, detail.as_deref())
    })
    .await
    .unwrap_or_else(|e| Err(crate::store::Error::BadValue(e.to_string())));
    if let Err(e) = res {
        tracing::warn!(instance, error = %e, "health update failed");
    }
    inner.app.notify_health(instance, state);
}
