//! GitHub notifications plugin (ADR 0003).
//!
//! The inbox *is* the unread-thread set: every sync lists notifications
//! (`all=true`, so provider-read flips reach the read model instead of
//! silently vanishing), the first run stages them as a snapshot, and
//! later syncs are incremental pages carrying an `If-None-Match` etag.
//! Tokens are pasted once and stored in the OS keychain; polling is
//! read-only (the plugin never marks notifications read).

pub mod ci;
pub mod model;

use std::time::Duration;

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::item::EventKind;
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};

use model::{GitHubOptions, RawNotification};

const MAX_PAGES: u32 = 10;
const TOKEN_KEY: &str = "token";

pub struct GithubPlugin;

#[async_trait::async_trait]
impl SourcePlugin for GithubPlugin {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "github",
            name: "GitHub",
        }
    }

    async fn run(
        &self,
        ctx: PluginContext,
        control: Control,
        out: tokio::sync::mpsc::Sender<PluginOutput>,
    ) -> Result<(), PluginError> {
        let mut control = control;
        let options = ctx
            .options
            .parse::<GitHubOptions>()
            .map_err(|e| PluginError::Config(e.to_string()))?;

        // --- Auth: paste a PAT once, keep it in the keychain. ----------
        let token = match ctx.secrets.get(TOKEN_KEY) {
            Ok(Some(token)) if !token.is_empty() => token,
            _ => {
                out.send(PluginOutput::Auth {
                    instance: ctx.instance.clone(),
                    prompt: AuthPrompt::PasteSecret {
                        label: "Paste your GitHub personal access token \
                               (classic PAT with `repo` or `notifications` scope)"
                            .into(),
                        secret_key: TOKEN_KEY.into(),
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
                    .set(TOKEN_KEY, &answer)
                    .map_err(|e| PluginError::Auth(e.to_string()))?;
                answer
            }
        };

        let mut cursor = ctx.cursor.clone();
        if cursor.is_empty() {
            cursor = Cursor::new();
        }

        // --- Initial run: paged snapshot over current notifications. ---
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        let snapshot_id = new_snapshot_id();
        let _final_etag = sync_pages(
            &ctx,
            &options,
            &token,
            &mut cursor,
            Some(&snapshot_id),
            &out,
        )
        .await?;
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

        // --- Steady state: poll with the etag, refresh on demand. -----
        let poll = Duration::from_secs(options.poll_secs.max(30));
        loop {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {
                    if let Err(e) = sync_pages(
                        &ctx, &options, &token, &mut cursor, None, &out,
                    )
                    .await
                    {
                        report_error(&ctx, &out, &e).await;
                        if matches!(e, PluginError::Auth(_)) {
                            return Err(e);
                        }
                    }
                }
                msg = control.recv() => {
                    match msg {
                        Some(ControlMsg::Refresh) => {
                            if let Err(e) = sync_pages(
                                &ctx, &options, &token, &mut cursor, None, &out,
                            )
                            .await
                            {
                                report_error(&ctx, &out, &e).await;
                                if matches!(e, PluginError::Auth(_)) {
                                    return Err(e);
                                }
                            }
                        }
                        Some(ControlMsg::AuthAnswer(_)) => {}
                        Some(ControlMsg::Shutdown) | None => return Ok(()),
                    }
                }
            }
        }
    }
}

async fn report_error(
    ctx: &PluginContext,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
    error: &PluginError,
) {
    let _ = out
        .send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::with_detail(SyncState::Backoff, error.to_string()),
        })
        .await;
}

/// Fetch all notification pages; emit one batch per page. `snapshot`
/// switches on the staging protocol for the run's pages. Returns the
/// final etag (when the server provides one).
async fn sync_pages(
    ctx: &PluginContext,
    options: &GitHubOptions,
    token: &str,
    cursor: &mut Cursor,
    snapshot: Option<&str>,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<Option<String>, PluginError> {
    let mut page: u32 = 1;
    let mut etag: Option<String> = cursor.get_str("etag").map(str::to_owned);
    let mut pages_emitted = 0u32;

    while page <= MAX_PAGES {
        let url = format!(
            "{}/notifications?all=true&per_page={}&page={}",
            options.api_base(),
            options.page_size.clamp(1, 100),
            page
        );
        let mut request = ctx.http.get(&url).bearer_auth(token);
        if page == 1 {
            if let Some(etag) = &etag {
                request = request.header(reqwest::header::IF_NONE_MATCH, etag);
            }
        }
        let response = request
            .send()
            .await
            .map_err(|e| PluginError::Transport(e.to_string()))?;

        match response.status() {
            reqwest::StatusCode::NOT_MODIFIED => {
                // Unchanged since the last sync: nothing to emit.
                tracing::debug!(instance = %ctx.instance, "notifications unchanged (304)");
                return Ok(etag.take());
            }
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
                return Err(PluginError::Auth(format!(
                    "token rejected ({})",
                    response.status()
                )));
            }
            reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(Duration::from_secs);
                return Err(PluginError::RateLimit { retry_after });
            }
            status if !status.is_success() => {
                return Err(PluginError::Transport(format!(
                    "notifications list failed: {status}"
                )));
            }
            _ => {}
        }

        let new_etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body: Vec<RawNotification> = response
            .json()
            .await
            .map_err(|e| PluginError::Transport(e.to_string()))?;

        if body.is_empty() {
            break;
        }
        let items: Vec<one_place_sdk::item::Item> = body
            .iter()
            .map(|raw| model::map_notification(&ctx.instance, raw, options.enrich_ci))
            .collect();
        let mut items = items;
        if options.enrich_ci && items.iter().any(|item| item.kind == EventKind::Ci) {
            ci::enrich_ci_items(ctx, &ctx.http, token, options, &mut items).await;
        }
        let is_last_page = (body.len() as u32) < options.page_size;
        if let Some(etag) = new_etag.clone() {
            cursor.set("etag", etag);
        }
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            snapshot.map(str::to_owned),
            items,
            Vec::new(),
            if is_last_page && snapshot.is_none() {
                Some(cursor.clone())
            } else {
                None
            },
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(batch)).await.ok();
        pages_emitted += 1;

        if is_last_page {
            break;
        }
        page += 1;
    }

    tracing::debug!(instance = %ctx.instance, pages = pages_emitted, "sync complete");
    Ok(cursor.get_str("etag").map(str::to_owned))
}
