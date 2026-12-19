//! Mock plugin: a provider-shaped fake that exercises the entire
//! pipeline — paged snapshots, cursors, auth prompts, refreshes, threads —
//! without any network. It powers the host integration tests until the
//! real providers arrive, and it is the template for provider plugins:
//! same `run` shape, same snapshot protocol.
//!
//! Behavior:
//!
//! 1. Optional `require_auth = true` option: emits
//!    `AuthPrompt::PasteSecret`, waits for `AuthAnswer::Secret`, stores
//!    it via the scoped secret store (proves the keychain path).
//! 2. Initial run: a two-page snapshot (a thread, an attention mention,
//!    reviews, CI failures), then `SnapshotDone` with cursor
//!    `{"mock": {"runs": N}}`.
//! 3. Every `ControlMsg::Refresh` afterwards emits an incremental batch:
//!    one new item (naming the run counter) plus a cursor update, so
//!    restart + reload of the persisted cursor demonstrably continues the
//!    sequence.

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};
use std::time::Duration;

pub struct MockPlugin;

#[async_trait::async_trait]
impl SourcePlugin for MockPlugin {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "mock",
            name: "Mock",
        }
    }

    async fn run(
        &self,
        ctx: PluginContext,
        control: Control,
        out: tokio::sync::mpsc::Sender<PluginOutput>,
    ) -> Result<(), PluginError> {
        let mut control = control;

        // --- 1. Optional auth gate -------------------------------
        if ctx
            .options
            .get("require_auth")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let authenticated = ctx
                .secrets
                .get("token")
                .ok()
                .flatten()
                .is_some_and(|t| !t.is_empty());
            if !authenticated {
                out.send(PluginOutput::Auth {
                    instance: ctx.instance.clone(),
                    prompt: AuthPrompt::PasteSecret {
                        label: "Paste the mock token (anything works)".into(),
                        secret_key: "token".into(),
                    },
                })
                .await
                .ok();
                let answer = loop {
                    match control.recv().await {
                        Some(ControlMsg::AuthAnswer(one_place_sdk::AuthAnswer::Secret(secret))) => {
                            break secret
                        }
                        Some(ControlMsg::Shutdown) | None => return Ok(()),
                        _ => continue,
                    }
                };
                ctx.secrets
                    .set("token", &answer)
                    .map_err(|e| PluginError::Auth(e.to_string()))?;
            }
        }

        // --- 2. Snapshot: two pages, then Done --------------------
        let mut cursor = ctx.cursor.clone();
        let runs = cursor.get_i64("mock.runs").unwrap_or(0) + 1;
        cursor.set("mock.runs", runs);
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        let snapshot_id = new_snapshot_id();
        let base = chrono::Utc::now() - Duration::from_secs(60 * 90);
        let mut items = Vec::new();
        // Page 1: the thread + the mention that needs you.
        items.push(item(
            &ctx,
            format!("run{runs}-thread-0"),
            EventKind::Mention,
            "Wael",
            "Design review for the triage flow",
            Some(true),
            base,
        ));
        items.push(reply(
            &ctx,
            format!("run{runs}-thread-0"),
            format!("run{runs}-thread-1"),
            "Priya",
            "Left two comments on the pane transitions.",
            base,
        ));
        items.push(item(
            &ctx,
            format!("run{runs}-pr-7"),
            EventKind::Review,
            "Dana",
            "MR !412 needs your review",
            Some(true),
            base,
        ));
        let page1 = SyncBatch::new(
            ctx.instance.clone(),
            Some(snapshot_id.clone()),
            items,
            vec![],
            None,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(page1)).await.ok();

        let mut items = Vec::new();
        items.push(item(
            &ctx,
            format!("run{runs}-mail-3"),
            EventKind::Mail,
            "Outlook",
            "Q1 planning: calendar invite",
            Some(false),
            base,
        ));
        items.push(item(
            &ctx,
            format!("run{runs}-ci-9"),
            EventKind::Ci,
            "GitLab CI",
            "Pipeline failed on main",
            Some(true),
            base,
        ));
        items.push(item(
            &ctx,
            format!("run{runs}-chat-2"),
            EventKind::Message,
            "#platform",
            "Standup notes are in the doc",
            Some(false),
            base,
        ));
        let page2 = SyncBatch::new(
            ctx.instance.clone(),
            Some(snapshot_id.clone()),
            items,
            vec![],
            None,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(page2)).await.ok();

        out.send(PluginOutput::SnapshotDone {
            instance: ctx.instance.clone(),
            snapshot_id,
            cursor: Some(cursor.clone()),
        })
        .await
        .ok();
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Healthy),
        })
        .await
        .ok();

        // --- 3. Serve refreshes incrementally --------------------
        let mut refreshes = 0i64;
        loop {
            match control.recv().await {
                Some(ControlMsg::Refresh) => {
                    refreshes += 1;
                    let id = format!("run{runs}-refresh{refreshes}");
                    let mut extra = item(
                        &ctx,
                        id.clone(),
                        EventKind::Message,
                        "Mock",
                        format!("Refresh #{refreshes} on run {runs}"),
                        Some(true),
                        chrono::Utc::now(),
                    );
                    extra.body = Body::markdown("A **new** item arrived via `Refresh`.");
                    cursor.set("mock.refreshes", refreshes);
                    let batch = SyncBatch::new(
                        ctx.instance.clone(),
                        None,
                        vec![extra],
                        vec![],
                        Some(cursor.clone()),
                    )
                    .map_err(|e| PluginError::Config(e.to_string()))?;
                    out.send(PluginOutput::Batch(batch)).await.ok();
                }
                Some(ControlMsg::AuthAnswer(_)) => {}
                Some(ControlMsg::Shutdown) | None => return Ok(()),
            }
        }
    }
}

fn item(
    ctx: &PluginContext,
    native_id: String,
    kind: EventKind,
    actor: &str,
    title: impl Into<String>,
    unread: Option<bool>,
    base: chrono::DateTime<chrono::Utc>,
) -> Item {
    let mut it = Item::new(ItemKey::new(&ctx.instance, native_id), kind);
    it.actor = actor.to_owned();
    it.title = title.into();
    it.body = Body::plain("This is a mock body used to exercise the pipeline.");
    it.url = Some("https://example.com/mock".to_owned());
    if let Some(unread) = unread {
        it.source_unread = unread;
    }
    it.attention = matches!(kind, EventKind::Mention);
    it.occurred_at = base;
    it
}

fn reply(
    ctx: &PluginContext,
    thread_root: String,
    native_id: String,
    actor: &str,
    title: &str,
    base: chrono::DateTime<chrono::Utc>,
) -> Item {
    let mut it = item(
        ctx,
        native_id,
        EventKind::Message,
        actor,
        title,
        Some(false),
        base,
    );
    it.thread_id = Some(thread_root);
    it.thread_order = Some(1);
    it
}
