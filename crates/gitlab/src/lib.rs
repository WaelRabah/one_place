//! GitLab plugin: the to-do inbox.
//!
//! GitLab's `/api/v4/todos` is the reviewed-notification surface: one
//! entry per open todo (mention, review request, build failure, …).
//! Open todos map to items with `source_unread: true`; todos marked as
//! done at GitLab simply disappear from later listings, so only the
//! initial snapshot (which reconciles) trims them here. Steady-state
//! polls are incremental pages; the cursor records the newest todo id
//! seen. Auth is a Private-Token PAT stored in the OS keychain.

pub mod model;

use std::time::Duration;

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};

use model::{GitLabOptions, RawTodo};

const MAX_PAGES: u32 = 10;
const TOKEN_KEY: &str = "token";

pub struct GitlabPlugin;

#[async_trait::async_trait]
impl SourcePlugin for GitlabPlugin {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "gitlab",
            name: "GitLab",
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
            .parse::<GitLabOptions>()
            .map_err(|e| PluginError::Config(e.to_string()))?;

        // --- Auth: paste a PAT once, keep it in the keychain. ----------
        let token = match ctx.secrets.get(TOKEN_KEY) {
            Ok(Some(token)) if !token.is_empty() => token,
            _ => {
                out.send(PluginOutput::Auth {
                    instance: ctx.instance.clone(),
                    prompt: AuthPrompt::PasteSecret {
                        label: "Paste your GitLab personal access token \
                               (`read_api` scope or finer)"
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

        // --- Initial run: paged snapshot over the open todos. ---------
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        let snapshot_id = new_snapshot_id();
        sync_pages(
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

        // --- Steady state: poll, refresh on demand. --------------------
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

/// Fetch todo pages; emit one batch per page. `snapshot` switches on the
/// staging protocol for the run's pages.
async fn sync_pages(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    cursor: &mut Cursor,
    snapshot: Option<&str>,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let mut page: u32 = 1;
    while page <= MAX_PAGES {
        let url = format!(
            "{}/todos?per_page={}&page={}",
            options.api_base(),
            options.page_size.clamp(1, 100),
            page
        );
        let response = ctx
            .http
            .get(&url)
            .header("PRIVATE-TOKEN", token)
            .send()
            .await
            .map_err(|e| PluginError::Transport(e.to_string()))?;

        match response.status() {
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
                    "todos list failed: {status}"
                )));
            }
            _ => {}
        }

        let body: Vec<RawTodo> = response
            .json()
            .await
            .map_err(|e| PluginError::Transport(e.to_string()))?;
        if body.is_empty() {
            break;
        }

        // Record the newest todo id in the cursor (documented shape:
        // `gitlab`: { "last_event_id": ... }).
        if let Some(newest) = body.iter().map(|todo| todo.id).max() {
            let prior = cursor.get_i64("last_event_id").unwrap_or(i64::MIN);
            if newest > prior {
                cursor.set("last_event_id", newest);
            }
        }

        let items: Vec<one_place_sdk::item::Item> = body
            .iter()
            .map(|raw| model::map_todo(&ctx.instance, raw))
            .collect();
        let is_last_page = (body.len() as u32) < options.page_size;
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

        if is_last_page {
            break;
        }
        page += 1;
    }
    Ok(())
}
