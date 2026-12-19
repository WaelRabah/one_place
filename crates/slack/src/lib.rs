//! Slack plugin (ADR 0002 + 0004): Web API backfill, identity cache,
//! and Socket Mode as the live layer.
//!
//! Sync shape:
//!
//! 1. `auth.test` validates the user token and gives our own user id
//!    (mention detection) and team url (deep links).
//! 2. `users.list` builds the identity cache (id -> display name),
//!    persisted in the cursor under `users` so restarts don't refetch.
//! 3. Initial run (no watermarks): for each non-archived conversation
//!    (DMs first, then channels, `max_channels` cap) fetch
//!    `conversations.history` once — the backfill — with items arriving
//!    *read* (the user has, by definition, already seen history older
//!    than the watermark we are about to set). Thread parents with
//!    replies are expanded via `conversations.replies`. All pages stage
//!    under one snapshot; `SnapshotDone` commits watermarks + identity
//!    cache per channel (`channels.<id>.latest`).
//! 4. Steady state: per-channel delta fetch with `oldest` = watermark;
//!    new messages arrive *unread* (`source_unread = true`), watermarks
//!    advance in incremental batches. Reading happens locally.
//!    Channels whose initial backfill truncated are tracked explicitly
//!    (`backfill_done`) and re-enter the backfill path here — arriving
//!    read, budget-bounded — instead of delta-ing from watermark 0,
//!    which would refetch their whole history as unread arrivals.
//!
//! Cursor (documented in the SDK): `{ channels: { "<id>": { "latest",
//! "backfill_done" } }, users: { "<id>": name } }`.

pub mod model;
pub mod socket;

use std::collections::HashMap;
use std::time::Duration;

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::item::Item;
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};

use model::{AuthTest, RawChannel, RawMember, RawMessage, SlackOptions};

const TOKEN_KEY: &str = "token";
/// `conversations.history` page size requested on every page.
const HISTORY_PAGE: usize = 200;
/// Hard cap on items in any single emitted [`SyncBatch`]. The SDK accepts
/// up to `MAX_BATCH_ITEMS` (500); we emit at most 400 so a batch cannot
/// approach the SDK limit (callers may append removals etc.), and the
/// cursor is committed only with the final chunk of a poll.
const MAX_SENT_ITEMS: usize = 400;

/// The Slack plugin. Construct with [`SlackPlugin::new`] (or `default`);
/// tests inject an in-memory Socket Mode transport with
/// [`SlackPlugin::with_socket_connector`].
pub struct SlackPlugin {
    /// Builds the Socket Mode transport for a wss URL; `None` dials the
    /// real websocket. Test injection only.
    socket_connector: Option<socket::SocketConnector>,
}

impl SlackPlugin {
    pub fn new() -> Self {
        Self {
            socket_connector: None,
        }
    }

    /// Run against a fake Socket Mode transport instead of a real
    /// websocket. The connector receives the wss URL
    /// `apps.connections.open` returned.
    #[doc(hidden)]
    pub fn with_socket_connector(connector: socket::SocketConnector) -> Self {
        Self {
            socket_connector: Some(connector),
        }
    }
}

impl Default for SlackPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-run state reused across syncs: identities and auth info.
pub(crate) struct SlackState {
    identities: HashMap<String, String>,
    own_user_id: String,
    team_url: String,
    /// Channel metadata cache, warmed by every poll so Socket Mode
    /// events can map names/DM counterparts.
    channels: HashMap<String, model::RawChannel>,
    /// Socket Mode `native_id`s (`channel:ts`) already emitted by the live
    /// layer this run. The store dedupes by `native_id` too (an upsert is
    /// a no-op for identical content), so this only avoids re-sending
    /// identical content — the watermark must never gate delivery, since
    /// out-of-order older messages can be unseen (see socket.rs). Edits
    /// (`message_changed`) bypass this set: same id, new body.
    seen_socket_ids: std::collections::HashSet<String>,
}
#[async_trait::async_trait]
impl SourcePlugin for SlackPlugin {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "slack",
            name: "Slack",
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
            .parse::<SlackOptions>()
            .map_err(|e| PluginError::Config(e.to_string()))?;

        // --- Auth: paste a user token once, keep it in the keychain. ---
        let token = match ctx.secrets.get(TOKEN_KEY) {
            Ok(Some(token)) if !token.is_empty() => token,
            _ => {
                out.send(PluginOutput::Auth {
                    instance: ctx.instance.clone(),
                    prompt: AuthPrompt::PasteSecret {
                        label: "Paste your Slack user token (xoxp-…, read scope)".into(),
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
        let mut state = match bootstrap(&ctx, &token, &mut cursor, &options).await {
            Ok(state) => state,
            Err(e) => return Err(e),
        };

        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        // --- Initial or resumed sync. --------------------------------
        if cursor.get("channels").is_none() {
            let snapshot_id = new_snapshot_id();
            let staged = backfill_snapshot(
                &ctx,
                &token,
                &mut state,
                &options,
                &mut cursor,
                &snapshot_id,
                &out,
            )
            .await?;
            if staged == 0 {
                // All-empty (or all-truncated) backfill stages no
                // snapshot members, so the ingestor's abandoned-snapshot
                // guard ignores the SnapshotDone below and would never
                // save the cursor — every restart would rerun the
                // initial backfill. Commit the cursor mutations (users
                // cache, channel watermarks, backfill_done flags) with
                // an empty incremental batch instead (mirrors
                // graph-mail's `snapshot_all_folders`); the SnapshotDone
                // still follows, harmlessly skipped by reconcile.
                let batch = SyncBatch::new(
                    ctx.instance.clone(),
                    None,
                    Vec::new(),
                    Vec::new(),
                    Some(cursor.clone()),
                )
                .map_err(|e| PluginError::Config(e.to_string()))?;
                out.send(PluginOutput::Batch(batch)).await.ok();
            }
            out.send(PluginOutput::SnapshotDone {
                instance: ctx.instance.clone(),
                snapshot_id,
                cursor: Some(cursor.clone()),
            })
            .await
            .ok();
        } else {
            poll_incremental(&ctx, &token, &mut state, &options, &mut cursor, &out).await?;
        }
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Healthy),
        })
        .await
        .ok();

        // --- Steady state. -------------------------------------------
        if options.socket_mode {
            let app_token = socket::obtain_app_token(&ctx, &mut control, &out).await?;
            if app_token.is_empty() {
                // Shutdown arrived during the prompt.
                return Ok(());
            }
            out.send(PluginOutput::Status {
                instance: ctx.instance.clone(),
                status: one_place_sdk::SourceStatus::with_detail(
                    SyncState::Healthy,
                    "socket mode live",
                ),
            })
            .await
            .ok();
            return socket::run_socket_mode(
                &ctx,
                &token,
                &app_token,
                &options,
                &mut state,
                &mut cursor,
                &mut control,
                &out,
                self.socket_connector.clone(),
            )
            .await;
        }

        let poll = Duration::from_secs(options.poll_secs.max(20));
        loop {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {
                    if let Err(e) = poll_incremental(
                        &ctx, &token, &mut state, &options, &mut cursor, &out,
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
                            if let Err(e) = poll_incremental(
                                &ctx, &token, &mut state, &options, &mut cursor, &out,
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

pub(crate) async fn report_error(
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

/// Validate the token, load the identities (cache first, refresh if the
/// cache is cold), stash our own user id + team url in the state.
async fn bootstrap(
    ctx: &PluginContext,
    token: &str,
    cursor: &mut Cursor,
    options: &SlackOptions,
) -> Result<SlackState, PluginError> {
    let auth: AuthTest = slack_get(ctx, &options.base_url, token, "auth.test", &[]).await?;
    if !auth.ok {
        return Err(PluginError::Auth("token rejected".into()));
    }

    // Identity cache from the cursor; refresh on first run.
    let mut identities: HashMap<String, String> = HashMap::new();
    if let Some(serde_json::Value::Object(map)) = cursor.get("users").cloned() {
        for (id, name) in map {
            if let Some(name) = name.as_str() {
                identities.insert(id, name.to_owned());
            }
        }
    }
    if identities.is_empty() {
        let api_base = options.base_url.clone();
        let members: Vec<RawMember> = slack_get_list(
            ctx,
            &api_base,
            token,
            "users.list",
            "members",
            options.max_users,
            &[],
        )
        .await?;
        identities = members
            .iter()
            .filter(|m| !m.deleted)
            .map(|m| (m.id.clone(), m.display()))
            .collect();
        // Persist the identity cache in the cursor (bounded by
        // max_users; the store rejects oversized cursors loudly).
        for (id, name) in &identities {
            cursor.set(&format!("users.{id}"), name.clone());
        }
    }

    Ok(SlackState {
        identities,
        own_user_id: auth.user_id,
        team_url: auth.url,
        channels: HashMap::new(),
        seen_socket_ids: std::collections::HashSet::new(),
    })
}

/// First full sync: enumerate conversations, fetch each channel's recent
/// history (arriving read), expand thread parents, stage everything
/// under one snapshot. The per-channel budget is
/// [`SlackOptions::history_limit`] (clamped); history is paged by 200
/// until the budget is spent or the channel is exhausted. The cursor
/// mutated here is committed only by `SnapshotDone` (see `run`), never
/// by a staged batch.
async fn backfill_snapshot(
    ctx: &PluginContext,
    token: &str,
    state: &mut SlackState,
    options: &SlackOptions,
    cursor: &mut Cursor,
    snapshot_id: &str,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<usize, PluginError> {
    let channels = enumerate_channels(ctx, &options.base_url, token, options).await?;
    // Keep the channel cache warm for Socket Mode event mapping.
    state.channels = channels.iter().map(|c| (c.id.clone(), c.clone())).collect();
    let api_base = options.base_url.clone();
    let budget = options.history_limit();
    let mut staged = 0usize;

    for channel in &channels {
        let fetched = fetch_channel_history(ctx, &api_base, token, &channel.id, None, budget).await;
        let messages = &fetched.messages;

        staged += emit_channel_page(ctx, state, channel, messages, snapshot_id, out).await?;

        // Per-channel completion, recorded explicitly in the cursor:
        // `SnapshotDone` below commits the whole cursor — watermarks
        // AND these flags together — so a channel whose backfill
        // truncated must NOT be inferred "complete" from the mere
        // presence of `channels` in the cursor on a later run (that
        // presence is what routes every later sync past this path).
        //
        // Watermark: the newest ts fetched this sync. Sound when
        // paging exhausted the channel OR stopped at the
        // `history_limit` budget (deliberately fetched only the newest
        // N — everything older is simply not backfilled, and later
        // deltas resume from this watermark). Unsound on an error
        // truncation: the fetched set is the newest prefix and the
        // unfetched older tail would be skipped forever, so we leave
        // `latest` unset (and `backfill_done` false) and
        // `poll_incremental` retries this channel through the backfill
        // path, arriving read — never as unread delta entries from 0.
        // Everything fetched here arrived as read history.
        if fetched.complete() {
            let watermark = match newest_ts(messages) {
                Some(newest) => newest,
                None => chrono::Utc::now().timestamp() as f64,
            };
            cursor.set(&format!("channels.{}.latest", channel.id), watermark);
            set_backfill_done(cursor, &channel.id, true);
        } else {
            set_backfill_done(cursor, &channel.id, false);
            tracing::warn!(
                channel = %channel.id,
                fetched = messages.len(),
                "backfill paging truncated by error; no watermark set, channel stays marked pending-backfill (retried as read history next sync)"
            );
        }

        // Expand threads for parents with replies (bounded). Replies
        // page with the same cursor discipline, capped per parent.
        for message in messages {
            if message.reply_count > 0 && message.thread_ts.as_deref() == Some(&message.ts) {
                let replies = fetch_history_pages(
                    ctx,
                    &api_base,
                    token,
                    &HistoryParams {
                        method: "conversations.replies",
                        channel_id: &channel.id,
                        thread_ts: Some(&message.ts),
                        oldest: None,
                        budget: HISTORY_PAGE,
                    },
                )
                .await
                .unwrap_or_else(|_| empty_fetch())
                .messages;
                staged +=
                    emit_channel_page(ctx, state, channel, &replies, snapshot_id, out).await?;
            }
        }
    }
    Ok(staged)
}

/// Record one channel's backfill state in the cursor. `false` marks
/// the channel pending-backfill: its initial backfill truncated (or
/// never ran) and `poll_incremental` must retry it through the
/// backfill path, arriving read, until a fetch completes.
fn set_backfill_done(cursor: &mut Cursor, channel_id: &str, done: bool) {
    cursor.set(&format!("channels.{channel_id}.backfill_done"), done);
}

/// Whether the channel's initial backfill completed. A channel with
/// no `backfill_done` marker at all predates the marker (or was never
/// enumerated): fall back to the presence of a watermark — a cursor
/// seeded with `latest` by hand (older installs, tests) is a channel
/// with an established position, so delta from it as before. Only an
/// explicit `false` (a truncated backfill) or the total absence of
/// both markers (never backfilled) routes through the backfill path.
fn is_backfill_done(cursor: &Cursor, channel_id: &str) -> bool {
    match cursor.get(&format!("channels.{channel_id}.backfill_done")) {
        Some(value) => value.as_bool().unwrap_or(false),
        None => cursor
            .get(&format!("channels.{channel_id}.latest"))
            .is_some(),
    }
}

/// Steady state: per-channel deltas since the watermark. New messages
/// arrive unread. History pages by 200 until the range since the
/// watermark is exhausted. If paging stops early (page error), the
/// fetched messages are still emitted but the watermark does *not*
/// move: history is newest-first, so the fetched set is the newest
/// prefix and advancing to its max would skip the unfetched older
/// tail forever (`HistoryEnd::Truncated` guard in the fetcher). The next
/// poll re-fetches from the old watermark and the store dedupes by
/// `native_id`. Only a complete fetch advances the watermark, to the
/// max ts actually fetched. Items are emitted in chunks of at most
/// [`MAX_SENT_ITEMS`]; the cursor rides only on the final chunk for
/// the channel, so it commits together with the last items it
/// describes. (Note: incremental batches commit their cursor per
/// batch, unlike snapshot batches whose cursor lands with
/// `SnapshotDone`.)
///
/// One exception: a channel whose initial backfill never completed
/// (`backfill_done = false`, e.g. its `SnapshotDone` committed the
/// other channels' watermarks but left this one pending) re-enters
/// the backfill path — budget-bounded like the first run, arriving
/// read — instead of delta-ing from watermark 0, which would
/// refetch its whole history as unread new arrivals (version-bumping
/// the read rows the truncated backfill already staged). On
/// completion its pending mark clears and the watermark is set, in
/// the same cursor commit.
pub(crate) async fn poll_incremental(
    ctx: &PluginContext,
    token: &str,
    state: &mut SlackState,
    options: &SlackOptions,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let channels = enumerate_channels(ctx, &options.base_url, token, options).await?;
    // Keep the channel cache warm for Socket Mode event mapping.
    state.channels = channels.iter().map(|c| (c.id.clone(), c.clone())).collect();
    let api_base = options.base_url.clone();
    for channel in &channels {
        if !is_backfill_done(cursor, &channel.id) {
            // Pending backfill: retry as history, not as deltas.
            // Budget-bounded like the first run; items arrive read.
            // On truncation the fetched newest prefix is emitted (the
            // store dedupes it against the earlier truncated stage)
            // and the channel stays pending; on completion the
            // pending mark clears with the watermark.
            let fetched = fetch_channel_history(
                ctx,
                &api_base,
                token,
                &channel.id,
                None,
                options.history_limit(),
            )
            .await;
            let messages = &fetched.messages;
            let mut items: Vec<Item> = messages
                .iter()
                .map(|m| {
                    model::map_message(
                        &ctx.instance,
                        channel,
                        m,
                        &state.identities,
                        &state.own_user_id,
                        &state.team_url,
                        false,
                    )
                })
                .collect();
            // Thread expansion, mirroring `backfill_snapshot`.
            for message in messages {
                if message.reply_count > 0 && message.thread_ts.as_deref() == Some(&message.ts) {
                    let replies = fetch_history_pages(
                        ctx,
                        &api_base,
                        token,
                        &HistoryParams {
                            method: "conversations.replies",
                            channel_id: &channel.id,
                            thread_ts: Some(&message.ts),
                            oldest: None,
                            budget: HISTORY_PAGE,
                        },
                    )
                    .await
                    .unwrap_or_else(|_| empty_fetch())
                    .messages;
                    items.extend(replies.iter().map(|m| {
                        model::map_message(
                            &ctx.instance,
                            channel,
                            m,
                            &state.identities,
                            &state.own_user_id,
                            &state.team_url,
                            false,
                        )
                    }));
                }
            }
            if fetched.complete() {
                let watermark = match newest_ts(messages) {
                    Some(newest) => newest,
                    None => chrono::Utc::now().timestamp() as f64,
                };
                cursor.set(&format!("channels.{}.latest", channel.id), watermark);
                set_backfill_done(cursor, &channel.id, true);
            } else {
                // Stays pending. The fetched prefix emits below with
                // the cursor riding the final chunk: the cursor
                // commits the OTHER channels' progress from this poll
                // (and the still-false flag), never a watermark past
                // the unfetched tail.
                tracing::warn!(
                    channel = %channel.id,
                    fetched = messages.len(),
                    "pending backfill truncated again; channel stays pending (retried next sync)"
                );
            }
            if !items.is_empty() {
                emit_incremental(ctx, items, Some(cursor.clone()), out).await?;
            }
            continue;
        }
        let watermark = cursor
            .get_f64(&format!("channels.{}.latest", channel.id))
            .unwrap_or(0.0);
        // No budget: page until exhausted (or a page errors — partial
        // results are still emitted, but the watermark stays put).
        let fetched = fetch_channel_history(
            ctx,
            &api_base,
            token,
            &channel.id,
            Some(watermark),
            usize::MAX,
        )
        .await;
        let messages = &fetched.messages;
        if messages.is_empty() {
            continue;
        }
        let mut items: Vec<Item> = messages
            .iter()
            .map(|m| {
                model::map_message(
                    &ctx.instance,
                    channel,
                    m,
                    &state.identities,
                    &state.own_user_id,
                    &state.team_url,
                    true,
                )
            })
            .collect();
        // Suppress anything at/below the watermark we started from
        // (`oldest` is exclusive in the Slack API, so this is a belt-and-
        // braces filter only).
        items.retain(|item| {
            model::ts_to_f64(item.key.native_id.split(':').nth(1).unwrap_or_default())
                .map(|ts| ts > watermark)
                .unwrap_or(true)
        });
        // Reply expansion for new thread parents.
        for message in messages {
            if message.reply_count > 0 && message.thread_ts.as_deref() == Some(&message.ts) {
                let replies = fetch_history_pages(
                    ctx,
                    &api_base,
                    token,
                    &HistoryParams {
                        method: "conversations.replies",
                        channel_id: &channel.id,
                        thread_ts: Some(&message.ts),
                        oldest: None,
                        budget: HISTORY_PAGE,
                    },
                )
                .await
                .unwrap_or_else(|_| empty_fetch())
                .messages;
                items.extend(replies.iter().map(|m| {
                    model::map_message(
                        &ctx.instance,
                        channel,
                        m,
                        &state.identities,
                        &state.own_user_id,
                        &state.team_url,
                        true,
                    )
                }));
            }
        }
        if items.is_empty() {
            continue;
        }
        // Advance the watermark only on a non-truncated fetch, to the
        // max ts actually fetched this sync — never past a message we
        // did not fetch. (Reply expansions don't count: a reply newer
        // than its parent could still sit below unfetched history
        // pages, so the history max is the only safe value, and only
        // once the range is exhausted.)
        if fetched.complete() {
            let newest = newest_ts(messages).unwrap_or(watermark).max(watermark);
            cursor.set(&format!("channels.{}.latest", channel.id), newest);
        } else {
            tracing::warn!(
                channel = %channel.id,
                fetched = messages.len(),
                "delta paging incomplete; watermark unchanged at {watermark} (will retry)"
            );
        }
        emit_incremental(ctx, items, Some(cursor.clone()), out).await?;
    }
    // Every poll ends with exactly one cursor-only batch via
    // `emit_incremental`'s empty path. Channels whose items rode the
    // per-channel batches above already committed the cursor with
    // those items; this tail emission covers the cases with nothing
    // to ride on (a pending channel that completed with zero
    // messages, an empty-but-complete delta fetch) and re-commits
    // the final cursor value after the last per-channel batch (a
    // harmless idempotent save when the last advancing channel was
    // also the last to emit). Emitting unconditionally — once per
    // poll, not per channel — keeps hosts and tests able to
    // synchronize on "the poll finished" without racing an empty
    // poll that emitted nothing at all; the batch carries no items,
    // so the store's ingest report stays `inbox_changed = false` and
    // no UI churn follows.
    emit_incremental(ctx, Vec::new(), Some(cursor.clone()), out).await?;
    Ok(())
}

/// Newest ts among raw messages actually fetched, if any.
fn newest_ts(messages: &[RawMessage]) -> Option<f64> {
    messages
        .iter()
        .filter_map(|m| model::ts_to_f64(&m.ts))
        .fold(None, |acc: Option<f64>, ts| {
            Some(acc.map_or(ts, |a: f64| a.max(ts)))
        })
}

/// Emit incremental items in `MAX_SENT_ITEMS` chunks. The cursor (when
/// given) rides only on the final chunk, so it commits together with
/// the last items it describes and cannot inflate any single batch past
/// the cap. An empty item list still emits one cursor-only batch when a
/// cursor is given, so watermark-only progressions are not lost.
async fn emit_incremental(
    ctx: &PluginContext,
    items: Vec<Item>,
    cursor: Option<Cursor>,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    if items.is_empty() {
        if let Some(cursor) = cursor {
            let batch = SyncBatch::new(ctx.instance.clone(), None, items, Vec::new(), Some(cursor))
                .map_err(|e| PluginError::Config(e.to_string()))?;
            let _ = out.send(PluginOutput::Batch(batch)).await;
        }
        return Ok(());
    }
    let chunks: Vec<&[Item]> = items.chunks(MAX_SENT_ITEMS).collect();
    let last = chunks.len() - 1;
    for (index, chunk) in chunks.into_iter().enumerate() {
        let batch_cursor = if index == last { cursor.clone() } else { None };
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            None,
            chunk.to_vec(),
            Vec::new(),
            batch_cursor,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        let _ = out.send(PluginOutput::Batch(batch)).await;
    }
    Ok(())
}

/// Stage one channel's messages (history or replies) as snapshot batch
/// pages, chunked at [`MAX_SENT_ITEMS`]. Snapshot pages carry no cursor
/// — the watermark commits only with `SnapshotDone`.
async fn emit_channel_page(
    ctx: &PluginContext,
    state: &SlackState,
    channel: &RawChannel,
    messages: &[RawMessage],
    snapshot_id: &str,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<usize, PluginError> {
    if messages.is_empty() {
        return Ok(0);
    }
    let items: Vec<Item> = messages
        .iter()
        .map(|m| {
            model::map_message(
                &ctx.instance,
                channel,
                m,
                &state.identities,
                &state.own_user_id,
                &state.team_url,
                false,
            )
        })
        .collect();
    for chunk in items.chunks(MAX_SENT_ITEMS) {
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            Some(snapshot_id.to_owned()),
            chunk.to_vec(),
            Vec::new(),
            None,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(batch)).await.ok();
    }
    Ok(items.len())
}

/// One page of `conversations.history` / `conversations.replies`.
struct HistoryPage {
    messages: Vec<RawMessage>,
    /// `response_metadata.next_cursor`, empty when exhausted.
    next_cursor: String,
}

/// Parameters for one paged history fetch. Bundled so the paging loops
/// stay readable (and under clippy's argument count).
struct HistoryParams<'a> {
    method: &'a str,
    channel_id: &'a str,
    /// `conversations.replies` thread parent; `None` for history.
    thread_ts: Option<&'a str>,
    oldest: Option<f64>,
    budget: usize,
}

/// Fetch one history page (`limit=200`), following Slack's cursor shape:
/// `response_metadata.next_cursor` non-empty (with `has_more`) means
/// another page follows.
async fn fetch_history_page(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    params: &HistoryParams<'_>,
    cursor: Option<&str>,
) -> Result<HistoryPage, PluginError> {
    let limit = HISTORY_PAGE.to_string();
    let oldest_str = params.oldest.map(|o| o.to_string());
    let mut query: Vec<(&str, &str)> =
        vec![("channel", params.channel_id), ("limit", limit.as_str())];
    if let Some(ts) = params.thread_ts {
        query.push(("ts", ts));
    }
    if let Some(oldest) = oldest_str.as_deref() {
        query.push(("oldest", oldest));
    }
    if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
        query.push(("cursor", cursor));
    }
    let value: serde_json::Value = slack_get(ctx, api_base, token, params.method, &query).await?;
    if value.get("ok").and_then(|ok| ok.as_bool()) == Some(false) {
        let error = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("unknown");
        if error == "not_authed" || error == "invalid_auth" || error == "account_inactive" {
            return Err(PluginError::Auth(error.to_owned()));
        }
        return Err(PluginError::Transport(format!(
            "{}: {error}",
            params.method
        )));
    }
    let mut messages = Vec::new();
    if let Some(list) = value.get("messages").and_then(|l| l.as_array()) {
        for element in list {
            messages.push(
                serde_json::from_value(element.clone()).map_err(|e| {
                    PluginError::Transport(format!("{} decode: {e}", params.method))
                })?,
            );
        }
    }
    let has_more = value
        .get("has_more")
        .and_then(|h| h.as_bool())
        .unwrap_or(false);
    let next_cursor = value
        .pointer("/response_metadata/next_cursor")
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_owned();
    // No cursor (or no more pages) means exhausted, whatever has_more says.
    let next_cursor = if !has_more {
        String::new()
    } else {
        next_cursor
    };
    Ok(HistoryPage {
        messages,
        next_cursor,
    })
}

/// How a history fetch ended. This distinction is what makes watermark
/// advancement sound: history is newest-first, so the fetched set is
/// the *newest* prefix. When paging ran to the channel's end
/// (`Exhausted`) or stopped because the `oldest` bound left nothing
/// newer (`OldestReached`), the whole relevant range was seen and
/// `watermark = max fetched ts` is sound. A *budget* stop
/// (`history_limit`) deliberately fetched only the newest N: the
/// watermark at the max fetched ts is exactly right too (everything
/// older is simply not backfilled — see `SlackOptions::history_limit`).
/// But an *error* stop (`Truncated`) leaves an unfetched older tail
/// that sits *below* the fetched max: advancing there would skip it
/// forever, so the watermark must not move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryEnd {
    Exhausted,
    OldestReached,
    BudgetReached,
    Truncated,
}

/// Fetched messages plus how paging ended (see [`HistoryEnd`]).
struct HistoryFetch {
    messages: Vec<RawMessage>,
    end: HistoryEnd,
}

impl HistoryFetch {
    fn complete(&self) -> bool {
        !matches!(self.end, HistoryEnd::Truncated)
    }
}

fn empty_fetch() -> HistoryFetch {
    HistoryFetch {
        messages: Vec::new(),
        end: HistoryEnd::Truncated,
    }
}

/// Page `conversations.history` / `conversations.replies` (200 per page)
/// following `cursor` / `response_metadata.next_cursor` + `has_more`
/// until exhausted, the `oldest` bound is reached (history returns
/// newest-first, so once a page's oldest message is at/below the bound
/// no older page can contain anything newer), or `budget` messages have
/// been fetched. On a mid-paging failure the messages fetched so far are
/// returned with `end = Truncated` — they are still emitted, but
/// callers must leave the watermark where it was so the unfetched older
/// remainder is retried next sync rather than skipped. Auth failures
/// propagate when nothing was fetched yet.
async fn fetch_history_pages(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    params: &HistoryParams<'_>,
) -> Result<HistoryFetch, PluginError> {
    let mut out: Vec<RawMessage> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut end = HistoryEnd::Truncated;
    loop {
        if out.len() >= params.budget {
            end = HistoryEnd::BudgetReached;
            break;
        }
        match fetch_history_page(ctx, api_base, token, params, cursor.as_deref()).await {
            Ok(page) => {
                let exhausted = page.next_cursor.is_empty();
                let reached_oldest = params.oldest.is_some_and(|bound| {
                    page.messages
                        .iter()
                        .filter_map(|m| model::ts_to_f64(&m.ts))
                        .all(|ts| ts <= bound)
                });
                out.extend(page.messages);
                if exhausted {
                    end = HistoryEnd::Exhausted;
                    break;
                }
                if reached_oldest {
                    end = HistoryEnd::OldestReached;
                    break;
                }
                cursor = Some(page.next_cursor);
            }
            Err(PluginError::Auth(e)) => {
                if out.is_empty() {
                    return Err(PluginError::Auth(e));
                }
                tracing::warn!(
                    channel = %params.channel_id,
                    fetched = out.len(),
                    error = %e,
                    "history paging stopped early (auth); keeping fetched messages, watermark unchanged"
                );
                break;
            }
            Err(e) => {
                if out.is_empty() {
                    // Nothing fetched yet: behave like the old single-page
                    // callers (warn + empty) rather than failing the sync.
                    tracing::warn!(channel = %params.channel_id, error = %e, "history failed");
                    break;
                }
                tracing::warn!(
                    channel = %params.channel_id,
                    fetched = out.len(),
                    error = %e,
                    "history paging stopped early; keeping fetched messages (watermark unchanged)"
                );
                break;
            }
        }
    }
    if out.len() > params.budget && params.budget != usize::MAX {
        out.truncate(params.budget);
    }
    Ok(HistoryFetch { messages: out, end })
}

/// `conversations.history` for one channel: paged by 200 from `oldest`
/// (inclusive bound handled by the caller filter) up to `budget`
/// messages. Partial results on mid-paging failure still return what
/// was fetched (`end = Truncated`); see [`fetch_history_pages`].
async fn fetch_channel_history(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    channel_id: &str,
    oldest: Option<f64>,
    budget: usize,
) -> HistoryFetch {
    let params = HistoryParams {
        method: "conversations.history",
        channel_id,
        thread_ts: None,
        oldest,
        budget,
    };
    fetch_history_pages(ctx, api_base, token, &params)
        .await
        .unwrap_or_else(|_| empty_fetch())
}

/// Enumerate conversations: DMs and MPIMs first, then channels,
/// skipping archived, capped at `max_channels` channels (DMs always
/// included).
async fn enumerate_channels(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    options: &SlackOptions,
) -> Result<Vec<RawChannel>, PluginError> {
    let mut ims: Vec<RawChannel> = slack_get_list(
        ctx,
        api_base,
        token,
        "conversations.list",
        "channels",
        200,
        &[("types", "im,mpim"), ("limit", "200")],
    )
    .await?;
    let mut channels: Vec<RawChannel> = slack_get_list(
        ctx,
        api_base,
        token,
        "conversations.list",
        "channels",
        options.max_channels,
        &[
            ("types", "public_channel,private_channel"),
            ("limit", "200"),
        ],
    )
    .await?;
    ims.retain(|c| !c.is_archived);
    channels.retain(|c| !c.is_archived);
    channels.truncate(options.max_channels);
    ims.append(&mut channels);
    Ok(ims)
}

/// GET one JSON object from the Slack Web API with error mapping.
async fn slack_get<T: serde::de::DeserializeOwned>(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    method: &str,
    query: &[(&str, &str)],
) -> Result<T, PluginError> {
    let url = format!("{}/api/{method}", api_base.trim_end_matches('/'));
    let response = ctx
        .http
        .get(&url)
        .bearer_auth(token)
        .query(query)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;
    check_slack_status(response.status())?;
    response
        .json()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))
}

/// GET a list endpoint, following pagination cursors, capped at `cap`
/// elements in total.
async fn slack_get_list<T: serde::de::DeserializeOwned>(
    ctx: &PluginContext,
    api_base: &str,
    token: &str,
    method: &str,
    list_key: &str,
    cap: usize,
    extra: &[(&str, &str)],
) -> Result<Vec<T>, PluginError> {
    let mut out = Vec::new();
    let mut cursor_param: Option<String> = None;
    loop {
        let mut query: Vec<(String, String)> = extra
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some(cursor) = &cursor_param {
            query.push(("cursor".to_owned(), cursor.clone()));
        }
        let refs: Vec<(&str, &str)> = query
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let value: serde_json::Value = slack_get(ctx, api_base, token, method, &refs).await?;
        // Slack errors come with ok:false and 200 status.
        if value.get("ok").and_then(|ok| ok.as_bool()) == Some(false) {
            let error = value
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown");
            if error == "not_authed" || error == "invalid_auth" || error == "account_inactive" {
                return Err(PluginError::Auth(error.to_owned()));
            }
            return Err(PluginError::Transport(format!("{method}: {error}")));
        }
        if let Some(list) = value.get(list_key).and_then(|l| l.as_array()) {
            for element in list {
                out.push(
                    serde_json::from_value(element.clone())
                        .map_err(|e| PluginError::Transport(format!("{method} decode: {e}")))?,
                );
            }
        }
        let next = value
            .pointer("/response_metadata/next_cursor")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        match next {
            Some(next) => cursor_param = Some(next),
            None => break,
        }
        if out.len() >= cap {
            out.truncate(cap);
            break;
        }
    }
    Ok(out)
}

fn check_slack_status(status: reqwest::StatusCode) -> Result<(), PluginError> {
    match status {
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN => {
            Err(PluginError::Auth(format!("token rejected ({status})")))
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err(PluginError::RateLimit {
            retry_after: Some(Duration::from_secs(30)),
        }),
        s if s.is_success() => Ok(()),
        s => Err(PluginError::Transport(format!("slack api: {s}"))),
    }
}
