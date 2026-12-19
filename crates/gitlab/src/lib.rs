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
//! when that read fails; descriptions are cached across polls keyed by
//! the target's `updated_at`, so an unchanged MR/issue costs no read
//! on later polls (and a non-empty embedded `target.description`
//! skips the read entirely). Auth is a Private-Token PAT in the
//! keychain.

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

const TOKEN_KEY: &str = "token";

/// Cross-poll description cache, carried by `run` across snapshot
/// runs: target path → (`updated_at` fingerprint seen on the todos
/// payload, description read then). A run re-reads only when the path
/// is absent or the target's `updated_at` moved.
type DescriptionCache = HashMap<String, (Option<String>, Option<String>)>;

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
        // Descriptions survive across polls (see `DescriptionCache`):
        // unchanged targets cost no per-target read on later polls.
        let mut descriptions: DescriptionCache = HashMap::new();

        // --- Initial run: paged snapshot over the open todos. ---------
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        run_snapshot(&ctx, &options, &token, &mut cursor, &mut descriptions, &out).await?;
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
                    if let Err(e) = run_snapshot(
                        &ctx,
                        &options,
                        &token,
                        &mut cursor,
                        &mut descriptions,
                        &out,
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
                            if let Err(e) = run_snapshot(
                                &ctx,
                                &options,
                                &token,
                                &mut cursor,
                                &mut descriptions,
                                &out,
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

/// One full snapshot run: fetch and validate every page of the open
/// todos first, fold in per-target descriptions, emit the pages under
/// a fresh snapshot id, then commit with `SnapshotDone`. The host
/// reconciles transactionally at that point — items the snapshot did
/// not see (todos completed at GitLab) are deleted in the same
/// transaction that writes the cursor, so a crash mid-run never loses
/// the cursor or half-deletes the set.
///
/// Safety valve: if the listing needs more pages than the configured
/// budget (`max_pages`, default 20), the run fails *before* emitting
/// anything — no items, no staging rows, no cursor write. An
/// incomplete snapshot would otherwise delete live todos beyond the
/// cut, and emitting pages first would churn the first N pages every
/// poll while leaking their staging rows.
async fn run_snapshot(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    cursor: &mut Cursor,
    descriptions: &mut DescriptionCache,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let page_size = options.page_size.clamp(1, 100);
    let max_pages = options.max_pages();

    // --- Fetch + validate ALL pages before emitting anything. -------
    let mut pages: Vec<Vec<RawTodo>> = Vec::new();
    let mut page: u32 = 1;
    loop {
        let url = format!(
            "{}/todos?per_page={}&page={}",
            options.api_base(),
            page_size,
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
        let is_last_page = (body.len() as u32) < page_size;
        pages.push(body);

        if is_last_page {
            break;
        }
        if page >= max_pages {
            return Err(PluginError::Transport(format!(
                "todos listing exceeded {max_pages} pages; skipping reconcile"
            )));
        }
        page += 1;
    }

    // --- Pagination validated: fold descriptions in and emit. -------
    // The cursor advances only now that the whole listing is known to
    // fit the budget (documented shape: `gitlab`: { "last_event_id": ... }).
    if let Some(newest) = pages
        .iter()
        .flat_map(|p| p.iter())
        .map(|todo| todo.id)
        .max()
    {
        let prior = cursor.get_i64("last_event_id").unwrap_or(i64::MIN);
        if newest > prior {
            cursor.set("last_event_id", newest);
        }
    }

    let snapshot_id = new_snapshot_id();
    for body in &pages {
        let mut items = Vec::with_capacity(body.len());
        for raw in body {
            let description = resolve_description(ctx, options, token, raw, descriptions).await;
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
    }

    // An empty listing yields exactly one empty snapshot batch above
    // (page 1 is also the last page), which records the attempt the
    // host needs to reconcile the now-empty set.
    out.send(PluginOutput::SnapshotDone {
        instance: ctx.instance.clone(),
        snapshot_id,
        cursor: Some(cursor.clone()),
    })
    .await
    .ok();
    Ok(())
}

/// Resolve one todo's target description for this poll:
/// 1. a non-empty embedded `target.description` — used directly, no
///    per-target read at all;
/// 2. the cross-poll cache, when the target's `updated_at` fingerprint
///    matches what was cached — no read;
/// 3. a fresh read (`GET /projects/:id/merge_requests/:iid`, or the
///    issues equivalent), memoized into the cache (including `None`
///    results, so a failing read is not retried every poll while the
///    target stays unchanged).
///
/// Repeated todos on the same target within one run hit step 2 after
/// the first read, so they cost one read per run. Every failure
/// degrades to `None`; the mapper then falls back to the embedded
/// description or the bare summary. This is a read only: no diffs,
/// file contents, or other code are ever fetched.
async fn resolve_description(
    ctx: &PluginContext,
    options: &GitLabOptions,
    token: &str,
    raw: &RawTodo,
    cache: &mut DescriptionCache,
) -> Option<String> {
    if let Some(embedded) = raw
        .target
        .as_ref()
        .and_then(|t| t.description.as_deref())
        .filter(|d| !d.trim().is_empty())
    {
        return Some(embedded.to_owned());
    }
    let path = model::target_description_path(raw)?;
    let fingerprint = raw.target.as_ref().and_then(|t| t.updated_at.clone());
    if let Some((cached_fingerprint, cached)) = cache.get(&path) {
        if *cached_fingerprint == fingerprint {
            return cached.clone();
        }
    }
    let result = fetch_description_uncached(ctx, options, token, &path).await;
    cache.insert(path, (fingerprint, result.clone()));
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
