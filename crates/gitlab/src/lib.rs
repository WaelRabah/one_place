//! GitLab plugin: the to-do inbox.
//!
//! GitLab's `/api/v4/todos` is the reviewed-notification surface: one
//! entry per open todo (mention, review request, build failure, …).
//! Open todos map to items with `source_unread: true`. Every sync —
//! initial and steady-state polls alike — pages the full open-todo set
//! as a snapshot, so a todo marked done at GitLab reconciles away on
//! the next poll (the ingestor deletes snapshot-absent items in the
//! same transaction that commits the cursor). The cursor records the
//! newest todo id seen. Issue/MR todos additionally read the target's
//! `description` — never diffs or code — and degrade to the summary
//! when that read fails. Auth is a Private-Token PAT in the keychain.

pub mod model;

use std::collections::HashMap;
use std::time::Duration;

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};

use model::{GitLabOptions, RawTodo, TargetDescription};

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

        run_snapshot(&ctx, &options, &token, &mut cursor, &out).await?;
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Healthy),
        })
        .await
        .ok();

        // --- Steady state: poll, refresh on demand. --------------------
        // Each poll is a full snapshot run (see `run_snapshot`), so a
        // todo completed at GitLab disappears from its listing and the
        // host reconciles it away with the cursor commit.
        let poll = Duration::from_secs(options.poll_secs.max(30));
        loop {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {
                    if let Err(e) =
                        run_snapshot(&ctx, &options, &token, &mut cursor, &out).await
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
                            if let Err(e) =
                                run_snapshot(&ctx, &options, &token, &mut cursor, &out).await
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

/// One full snapshot run: page the open todos under a fresh snapshot
/// id, fold in per-target descriptions, then commit with
/// `SnapshotDone`. The host reconciles transactionally at that point —
/// items the snapshot did not see (todos completed at GitLab) are
/// deleted in the same transaction that writes the cursor, so a crash
/// mid-run never loses the cursor or half-deletes the set.
///
/// Safety valve: if the listing is truncated (`MAX_PAGES` reached with
/// a full page), nothing is committed — an incomplete snapshot would
/// otherwise delete live todos beyond the cut. `SnapshotDone` is
/// skipped entirely and the run fails so the next poll retries; the
/// ingestor also ignores a `SnapshotDone` whose staging is empty.
async fn run_snapshot(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let snapshot_id = new_snapshot_id();
    let mut descriptions: HashMap<String, Option<String>> = HashMap::new();
    let mut page: u32 = 1;
    loop {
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
        let is_last_page = (body.len() as u32) < options.page_size.clamp(1, 100);

        // Record the newest todo id in the cursor (documented shape:
        // `gitlab`: { "last_event_id": ... }).
        if let Some(newest) = body.iter().map(|todo| todo.id).max() {
            let prior = cursor.get_i64("last_event_id").unwrap_or(i64::MIN);
            if newest > prior {
                cursor.set("last_event_id", newest);
            }
        }

        let mut items = Vec::with_capacity(body.len());
        for raw in &body {
            let description = fetch_description(ctx, options, token, raw, &mut descriptions).await;
            items.push(model::map_todo_with_description(
                &ctx.instance,
                raw,
                description.as_deref(),
            ));
        }
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            Some(snapshot_id.clone()),
            items,
            Vec::new(),
            None,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(batch)).await.ok();

        if is_last_page {
            break;
        }
        if page >= MAX_PAGES {
            return Err(PluginError::Transport(format!(
                "todos listing exceeded {MAX_PAGES} pages; skipping reconcile"
            )));
        }
        page += 1;
    }

    out.send(PluginOutput::SnapshotDone {
        instance: ctx.instance.clone(),
        snapshot_id,
        cursor: Some(cursor.clone()),
    })
    .await
    .ok();
    Ok(())
}

/// Read one todo target's description (`GET
/// /projects/:id/merge_requests/:iid` or `.../issues/:iid`), memoized
/// per sync run so repeated todos on the same MR/issue cost one read.
/// Every failure — transport, non-2xx, rate limit, malformed body,
/// missing ids — degrades to `None`; the caller then falls back to
/// the payload's embedded description or the bare summary. This is a
/// read only: no diffs, file contents, or other code are ever fetched.
async fn fetch_description(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    raw: &RawTodo,
    memo: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let path = model::target_description_path(raw)?;
    if let Some(cached) = memo.get(&path) {
        return cached.clone();
    }
    let result = fetch_description_uncached(ctx, options, token, &path).await;
    memo.insert(path, result.clone());
    result
}

async fn fetch_description_uncached(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    path: &str,
) -> Option<String> {
    let url = format!("{}{path}", options.api_base());
    let response = ctx
        .http
        .get(&url)
        .header("PRIVATE-TOKEN", token)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        tracing::debug!(
            instance = %ctx.instance,
            path,
            status = %response.status(),
            "description read failed; degrading to summary"
        );
        return None;
    }
    let body: TargetDescription = response.json().await.ok()?;
    body.description.filter(|d| !d.trim().is_empty())
}
