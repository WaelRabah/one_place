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
//!
//! Cursor (documented in the SDK): `{ channels: { "<id>": { "latest" } },
//! users: { "<id>": name } }`.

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
const HISTORY_PAGE: usize = 200;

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
            backfill_snapshot(
                &ctx,
                &token,
                &mut state,
                &options,
                &mut cursor,
                &snapshot_id,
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
    })
}

/// First full sync: enumerate conversations, fetch each channel's recent
/// history (arriving read), expand thread parents, stage everything
/// under one snapshot.
async fn backfill_snapshot(
    ctx: &PluginContext,
    token: &str,
    state: &mut SlackState,
    options: &SlackOptions,
    cursor: &mut Cursor,
    snapshot_id: &str,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let channels = enumerate_channels(ctx, &options.base_url, token, options).await?;
    // Keep the channel cache warm for Socket Mode event mapping.
    state.channels = channels.iter().map(|c| (c.id.clone(), c.clone())).collect();
    let api_base = options.base_url.clone();

    for channel in &channels {
        let messages: Vec<RawMessage> = slack_get_list(
            ctx,
            &api_base,
            token,
            "conversations.history",
            "messages",
            HISTORY_PAGE,
            &[("channel", channel.id.as_str()), ("limit", "200")],
        )
        .await
        .or_else(|e| {
            tracing::warn!(channel = %channel.id, error = %e, "history failed");
            Ok(Vec::new())
        })?;

        emit_channel_page(ctx, state, channel, &messages, snapshot_id, out).await?;

        // Watermark per channel: the newest ts we actually saw (better
        // than wall-now — it cannot skip messages that landed between
        // the last item and the sync moment). Everything fetched arrived
        // as read history; later deltas fetch strictly after it.
        let newest = messages
            .iter()
            .filter_map(|m| model::ts_to_f64(&m.ts))
            .fold(-1.0, f64::max);
        let watermark = if newest < 0.0 {
            chrono::Utc::now().timestamp() as f64
        } else {
            newest
        };
        cursor.set(&format!("channels.{}.latest", channel.id), watermark);

        // Expand threads for parents with replies (bounded).
        for message in &messages {
            if message.reply_count > 0 && message.thread_ts.as_deref() == Some(&message.ts) {
                let replies: Vec<RawMessage> = slack_get_list(
                    ctx,
                    &api_base,
                    token,
                    "conversations.replies",
                    "messages",
                    HISTORY_PAGE,
                    &[
                        ("channel", channel.id.as_str()),
                        ("ts", message.ts.as_str()),
                    ],
                )
                .await
                .unwrap_or_default();
                emit_channel_page(ctx, state, channel, &replies, snapshot_id, out).await?;
            }
        }
    }
    Ok(())
}

/// Steady state: per-channel deltas since the watermark. New messages
/// arrive unread.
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
        let watermark = cursor
            .get_f64(&format!("channels.{}.latest", channel.id))
            .unwrap_or(0.0);
        let oldest = watermark.to_string();
        let messages: Vec<RawMessage> = slack_get_list(
            ctx,
            &api_base,
            token,
            "conversations.history",
            "messages",
            HISTORY_PAGE,
            &[
                ("channel", channel.id.as_str()),
                ("oldest", oldest.as_str()),
                ("limit", "200"),
            ],
        )
        .await
        .or_else(|e| {
            tracing::warn!(channel = %channel.id, error = %e, "delta failed");
            Ok(Vec::new())
        })?;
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
        // Suppress the just-forwarded watermark itself (oldest is
        // exclusive in the Slack API).
        items.retain(|item| {
            model::ts_to_f64(item.key.native_id.split(':').nth(1).unwrap_or_default())
                .map(|ts| ts > watermark)
                .unwrap_or(true)
        });
        // Reply expansion for new thread parents.
        for message in &messages {
            if message.reply_count > 0 && message.thread_ts.as_deref() == Some(&message.ts) {
                let replies: Vec<RawMessage> = slack_get_list(
                    ctx,
                    &api_base,
                    token,
                    "conversations.replies",
                    "messages",
                    HISTORY_PAGE,
                    &[
                        ("channel", channel.id.as_str()),
                        ("ts", message.ts.as_str()),
                    ],
                )
                .await
                .unwrap_or_default();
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
        // Advance the watermark to the newest ts we actually saw.
        let newest = messages
            .iter()
            .filter_map(|m| model::ts_to_f64(&m.ts))
            .fold(watermark, f64::max);
        cursor.set(&format!("channels.{}.latest", channel.id), newest);
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            None,
            items,
            Vec::new(),
            Some(cursor.clone()),
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(batch)).await.ok();
    }
    Ok(())
}

/// Stage one channel's messages (history or replies) as a batch page.
/// Snapshot pages carry no cursor — the watermark commits with Done.
async fn emit_channel_page(
    ctx: &PluginContext,
    state: &SlackState,
    channel: &RawChannel,
    messages: &[RawMessage],
    snapshot_id: &str,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    if messages.is_empty() {
        return Ok(());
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
    let batch = SyncBatch::new(
        ctx.instance.clone(),
        Some(snapshot_id.to_owned()),
        items,
        Vec::new(),
        None,
    )
    .map_err(|e| PluginError::Config(e.to_string()))?;
    out.send(PluginOutput::Batch(batch)).await.ok();
    Ok(())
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
