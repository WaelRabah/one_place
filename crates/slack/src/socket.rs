//! Slack Socket Mode (ADR 0004): the live layer on top of the Web API
//! backfill. One websocket to Slack replaces polling as the primary
//! delivery path for new messages and mentions; the periodic Web API
//! poll stays as a catch-up safety net (a dropped socket must never
//! lose messages, and thread edits only surface through the poll).
//!
//! Envelope protocol: Slack pushes JSON envelopes (`events_api`,
//! `hello`, `disconnect`, …); every one must be acked fast with
//! `{"envelope_id": …}` or Slack redelivers and eventually kills the
//! connection. `events_api` payloads carry Events-API events
//! (`message`, `app_mention`, …).
//!
//! Watermark interplay: socket events map through the same
//! [`crate::model::map_message`] as poll results, arrive *unread*,
//! and advance the same per-channel watermarks — so a message seen by
//! the socket is never re-delivered by the safety-net poll. The
//! watermark never *gates* delivery, though: an out-of-order event
//! older than the watermark may still be unseen (a socket gap, a
//! slow channel), so plain messages are emitted and the store's
//! `native_id` upsert is the dedupe guard (identical content is a
//! no-op there). Edits (`message_changed`) upsert the same `native_id`
//! with the new body.
//!
//! The websocket itself is behind the [`SocketTransport`] trait so
//! integration tests inject an in-memory fake instead of standing up a
//! real WS server; the production transport is
//! [`tokio_tungstenite`] over rustls.

use std::time::Duration;

use futures_util::stream::StreamExt;
use futures_util::SinkExt;
use one_place_sdk::auth::PluginContext;
use one_place_sdk::cursor::Cursor;
use one_place_sdk::item::ItemKey;
use one_place_sdk::{Control, PluginError, PluginOutput, SyncBatch};
use std::sync::Arc;

use crate::model::{self, RawChannel, RawMessage, SlackOptions};
use crate::SlackState;

const APP_TOKEN_KEY: &str = "app_token";

/// One connected Socket Mode session. Public for test injection; the
/// production implementation is [`WssTransport`].
#[async_trait::async_trait]
pub trait SocketTransport: Send {
    /// The next envelope, or `None` when the connection closed.
    async fn next_envelope(&mut self) -> Option<serde_json::Value>;
    /// Send a raw text frame (acks). Must not block on reads.
    async fn send(&mut self, text: &str) -> Result<(), PluginError>;
}

/// Builds a connected transport for the wss URL `apps.connections.open`
/// returned. Public for test injection.
pub type SocketConnector = Arc<dyn Fn(&str) -> Box<dyn SocketTransport> + Send + Sync>;

/// The production transport: a split tokio-tungstenite websocket.
pub struct WssTransport {
    read: futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    write: futures_util::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tokio_tungstenite::tungstenite::Message,
    >,
}

#[async_trait::async_trait]
impl SocketTransport for WssTransport {
    async fn next_envelope(&mut self) -> Option<serde_json::Value> {
        loop {
            let message = self.read.next().await?.ok()?;
            match message {
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    match serde_json::from_str(&text) {
                        Ok(envelope) => return Some(envelope),
                        Err(e) => {
                            tracing::warn!(error = %e, "socket mode: undecodable frame");
                        }
                    }
                }
                tokio_tungstenite::tungstenite::Message::Ping(payload) => {
                    let pong = tokio_tungstenite::tungstenite::Message::Pong(payload);
                    if let Err(e) = self.write.send(pong).await {
                        tracing::warn!(error = %e, "socket mode: pong failed");
                        return None;
                    }
                }
                tokio_tungstenite::tungstenite::Message::Close(_) => return None,
                _ => continue,
            }
        }
    }

    async fn send(&mut self, text: &str) -> Result<(), PluginError> {
        self.write
            .send(tokio_tungstenite::tungstenite::Message::Text(
                text.to_owned(),
            ))
            .await
            .map_err(|e| PluginError::Transport(format!("socket mode send: {e}")))
    }
}

/// `GET /api/apps.connections.open` with the app-level token: returns
/// the one-time wss URL for this connection.
async fn apps_connections_open(
    ctx: &PluginContext,
    options: &SlackOptions,
    app_token: &str,
) -> Result<String, PluginError> {
    let url = format!(
        "{}/api/apps.connections.open",
        options.base_url.trim_end_matches('/')
    );
    let value: serde_json::Value = ctx
        .http
        .get(&url)
        .bearer_auth(app_token)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?
        .error_for_status()
        .map_err(|e| PluginError::Transport(e.to_string()))?
        .json()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;
    if value.get("ok").and_then(|ok| ok.as_bool()) != Some(true) {
        let error = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("unknown");
        return Err(PluginError::Auth(format!(
            "apps.connections.open: {error} (is the app token xapp-…?)"
        )));
    }
    value
        .get("url")
        .and_then(|u| u.as_str())
        .map(str::to_owned)
        .ok_or_else(|| PluginError::Transport("apps.connections.open: no url".into()))
}

/// Dial the production websocket for an already-resolved wss URL.
async fn dial(url: String) -> Result<Box<dyn SocketTransport>, PluginError> {
    let (ws, _response) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| PluginError::Transport(format!("socket mode connect: {e}")))?;
    let (write, read) = ws.split();
    Ok(Box::new(WssTransport { read, write }))
}

/// Prompt for the app-level token, mirroring the user-token prompt.
pub(crate) async fn obtain_app_token(
    ctx: &PluginContext,
    control: &mut Control,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<String, PluginError> {
    if let Ok(Some(token)) = ctx.secrets.get(APP_TOKEN_KEY) {
        if !token.is_empty() {
            return Ok(token);
        }
    }
    out.send(PluginOutput::Auth {
        instance: ctx.instance.clone(),
        prompt: one_place_sdk::AuthPrompt::PasteSecret {
            label: "Paste your Slack app-level token (xapp-…, connections:write)".into(),
            secret_key: APP_TOKEN_KEY.into(),
        },
    })
    .await
    .ok();
    loop {
        match control.recv().await {
            Some(one_place_sdk::ControlMsg::AuthAnswer(one_place_sdk::AuthAnswer::Secret(
                secret,
            ))) => {
                ctx.secrets
                    .set(APP_TOKEN_KEY, &secret)
                    .map_err(|e| PluginError::Auth(e.to_string()))?;
                return Ok(secret);
            }
            Some(one_place_sdk::ControlMsg::Shutdown) | None => return Ok(String::new()),
            _ => continue,
        }
    }
}

/// The socket-mode steady state. Reconnects with backoff; the Web API
/// poll runs alongside as the safety net at `3 × poll_secs`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_socket_mode(
    ctx: &PluginContext,
    user_token: &str,
    app_token: &str,
    options: &SlackOptions,
    state: &mut SlackState,
    cursor: &mut Cursor,
    control: &mut Control,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
    connector: Option<SocketConnector>,
) -> Result<(), PluginError> {
    let reconcile_every = Duration::from_secs((options.poll_secs.max(20) * 3).clamp(60, 900));
    let mut reconcile = tokio::time::interval(reconcile_every);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    reconcile.tick().await; // consume the immediate first tick

    let mut backoff = Duration::from_secs(1);
    loop {
        // Connect (injected connector for tests, real wss otherwise).
        // Both paths go through apps.connections.open — the app token is
        // validated by Slack even in tests.
        let url = match apps_connections_open(ctx, options, app_token).await {
            Ok(url) => url,
            Err(e) => {
                crate::report_error(ctx, out, &e).await;
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        };
        let mut transport: Box<dyn SocketTransport> = match &connector {
            Some(build) => build(&url),
            None => match dial(url).await {
                Ok(transport) => transport,
                Err(e) => {
                    crate::report_error(ctx, out, &e).await;
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                    continue;
                }
            },
        };
        backoff = Duration::from_secs(1);

        loop {
            tokio::select! {
                envelope = transport.next_envelope() => {
                    let Some(envelope) = envelope else {
                        tracing::info!("socket mode: connection closed; reconnecting");
                        break;
                    };
                    let kind = envelope.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    if kind == "disconnect" {
                        tracing::info!("socket mode: server asked to reconnect");
                        break;
                    }
                    // Ack everything fast, then process.
                    if let Some(id) = envelope.get("envelope_id").and_then(|i| i.as_str()) {
                        let ack = format!(r#"{{"envelope_id":"{id}"}}"#);
                        if let Err(e) = transport.send(&ack).await {
                            tracing::warn!(error = %e, "socket mode: ack failed");
                            break;
                        }
                    }
                    if kind == "events_api" {
                        if let Some(event) = envelope.pointer("/payload/event").cloned() {
                            handle_event(ctx, state, cursor, &event, out).await?;
                        }
                    }
                }
                _ = reconcile.tick() => {
                    if let Err(e) = crate::poll_incremental(ctx, user_token, state, options, cursor, out).await {
                        crate::report_error(ctx, out, &e).await;
                    }
                }
                msg = control.recv() => {
                    match msg {
                        Some(one_place_sdk::ControlMsg::Refresh) => {
                            if let Err(e) = crate::poll_incremental(ctx, user_token, state, options, cursor, out).await {
                                crate::report_error(ctx, out, &e).await;
                            }
                        }
                        Some(one_place_sdk::ControlMsg::AuthAnswer(_)) => {}
                        Some(one_place_sdk::ControlMsg::Shutdown) | None => return Ok(()),
                    }
                }
            }
        }
        // Connection lost: backoff, then dial again.
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

/// Map one Events-API event onto items, watermark advancement, or
/// removals. Published as pub(crate) so unit tests can drive it
/// directly.
pub(crate) async fn handle_event(
    ctx: &PluginContext,
    state: &mut SlackState,
    cursor: &mut Cursor,
    event: &serde_json::Value,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let kind = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let Some(channel_id) = event.get("channel").and_then(|c| c.as_str()) else {
        return Ok(());
    };

    match kind {
        "message" => {
            let subtype = event.get("subtype").and_then(|s| s.as_str());
            match subtype {
                // Edit: `event.message` carries the edited message with
                // the same ts; `event.previous_message` the old body.
                // Emit the new body under the same native_id so the
                // store upserts it (never gated by the watermark).
                Some("message_changed") => {
                    let Some(edited) = event.get("message") else {
                        return Ok(());
                    };
                    let Some(raw) = decode_message(edited) else {
                        return Ok(());
                    };
                    emit_edit(ctx, state, cursor, channel_id, &raw, out).await
                }
                Some("message_deleted") => {
                    let Some(deleted_ts) = event.get("deleted_ts").and_then(|t| t.as_str()) else {
                        return Ok(());
                    };
                    let key = ItemKey::new(&ctx.instance, format!("{channel_id}:{deleted_ts}"));
                    let batch = SyncBatch::new(
                        ctx.instance.clone(),
                        None,
                        Vec::new(),
                        vec![key],
                        Some(cursor.clone()),
                    )
                    .map_err(|e| PluginError::Config(e.to_string()))?;
                    out.send(PluginOutput::Batch(batch)).await.ok();
                    Ok(())
                }
                _ => {
                    let Some(raw) = decode_message(event) else {
                        return Ok(());
                    };
                    emit_message(ctx, state, cursor, channel_id, &raw, out).await
                }
            }
        }
        "app_mention" => {
            let Some(raw) = decode_message(event) else {
                return Ok(());
            };
            emit_message(ctx, state, cursor, channel_id, &raw, out).await
        }
        _ => Ok(()),
    }
}

fn decode_message(event: &serde_json::Value) -> Option<RawMessage> {
    let raw: RawMessage = serde_json::from_value(event.clone()).ok()?;
    model::ts_to_f64(&raw.ts)?;
    Some(raw)
}

/// One live message: synthesize (or look up) its channel, emit unread,
/// advance the watermark (monotonically). The watermark does *not*
/// gate delivery: an out-of-order message older than the watermark may
/// still be unseen, so it is kept — the store dedupes by `native_id`
/// (an identical re-send there is a no-op). To avoid spending a batch
/// on a byte-identical re-delivery we track the `native_id`s this live
/// layer already emitted this run; an exact repeat is suppressed by
/// identity, never by `ts <= watermark`.
async fn emit_message(
    ctx: &PluginContext,
    state: &mut SlackState,
    cursor: &mut Cursor,
    channel_id: &str,
    raw: &RawMessage,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let Some(ts) = model::ts_to_f64(&raw.ts) else {
        return Ok(());
    };
    let native_id = format!("{channel_id}:{}", raw.ts);
    if !state.seen_socket_ids.insert(native_id) {
        // Exact repeat already emitted by this socket session. The
        // store would no-op it anyway; just keep the watermark honest.
        advance_watermark(cursor, channel_id, ts);
        return Ok(());
    }

    let channel = synthesize_channel(state, channel_id, raw);
    let item = model::map_message(
        &ctx.instance,
        &channel,
        raw,
        &state.identities,
        &state.own_user_id,
        &state.team_url,
        true,
    );
    advance_watermark(cursor, channel_id, ts);
    let batch = SyncBatch::new(
        ctx.instance.clone(),
        None,
        vec![item],
        Vec::new(),
        Some(cursor.clone()),
    )
    .map_err(|e| PluginError::Config(e.to_string()))?;
    out.send(PluginOutput::Batch(batch)).await.ok();
    Ok(())
}

/// One edited message (`message_changed`): emit the updated item with
/// the *same* `native_id` (the message ts) and the new body so the
/// store upserts it. Edits arrive marked read (`source_unread = false`)
/// — they are not new arrivals; the only unread-raising effect is the
/// store's version bump when the body differs, which is the correct
/// "content changed, look again" signal. Never suppressed by the
/// watermark or the seen-set.
async fn emit_edit(
    ctx: &PluginContext,
    state: &mut SlackState,
    cursor: &mut Cursor,
    channel_id: &str,
    raw: &RawMessage,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let Some(ts) = model::ts_to_f64(&raw.ts) else {
        return Ok(());
    };
    // An edit proves the message exists locally; remember it so a later
    // plain re-delivery of the pre-edit body cannot resurrect stale
    // content over the edited body.
    state
        .seen_socket_ids
        .insert(format!("{channel_id}:{}", raw.ts));
    let channel = synthesize_channel(state, channel_id, raw);
    let item = model::map_message(
        &ctx.instance,
        &channel,
        raw,
        &state.identities,
        &state.own_user_id,
        &state.team_url,
        false,
    );
    advance_watermark(cursor, channel_id, ts);
    let batch = SyncBatch::new(
        ctx.instance.clone(),
        None,
        vec![item],
        Vec::new(),
        Some(cursor.clone()),
    )
    .map_err(|e| PluginError::Config(e.to_string()))?;
    out.send(PluginOutput::Batch(batch)).await.ok();
    Ok(())
}

/// Advance a channel watermark monotonically to `ts` (never backwards:
/// an out-of-order older message must not rewind the poll position).
fn advance_watermark(cursor: &mut Cursor, channel_id: &str, ts: f64) {
    let key = format!("channels.{channel_id}.latest");
    let current = cursor.get_f64(&key).unwrap_or(0.0);
    if ts > current {
        cursor.set(&key, ts);
    }
}

/// Channel metadata for a socket event: from the poll's channel cache
/// when known (names, DM counterpart), else synthesized minimally from
/// the event itself — the cache refreshes on every poll, so unknown
/// channels only render with a bare id until then. A 1:1 DM synthesized
/// here still names its peer: the counterpart is derivable from the
/// message (the other party of the conversation), so the label never
/// degrades to a bare "dm" for an unknown DM id.
fn synthesize_channel(state: &mut SlackState, channel_id: &str, raw: &RawMessage) -> RawChannel {
    if let Some(known) = state.channels.get(channel_id) {
        return known.clone();
    }
    let channel_type = raw.channel_type.clone().unwrap_or_else(|| "channel".into());
    let is_im = channel_type == "im";
    // 1:1 DM peer: our own message makes the *other* party unknown (we
    // cannot know the recipient from the event), but someone else's
    // message identifies the peer directly.
    let user = if is_im {
        match raw.user.as_deref() {
            Some(uid) if uid != state.own_user_id => Some(uid.to_owned()),
            _ => None,
        }
    } else {
        None
    };
    RawChannel {
        id: channel_id.to_owned(),
        name: None,
        is_archived: false,
        is_im,
        user,
        channel_type: Some(channel_type),
        members: Vec::new(),
        num_members: None,
    }
}
