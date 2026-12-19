//! Microsoft Graph mail plugin (plan steps 14–15): OAuth 2.0 device-code
//! login (delegated `Mail.Read`, refresh token in the keychain) and a
//! delta-query sync of one or more mail folders.
//!
//! Sync shape:
//!
//! 1. **Auth.** A refresh token in the keychain renews the access
//!    token silently; without one (or after `invalid_grant`) the plugin
//!    runs the device-code flow: the user gets a code + login URL via
//!    [`AuthPrompt::DeviceCode`], the plugin polls the token endpoint
//!    until the login lands, then stores the refresh token.
//! 2. **First run (no folder has a delta link):** snapshot across every
//!    configured folder (`GraphOptions::folder_list`). Each folder pages
//!    `/me/mailFolders/{folder}/messages` (`$top`, `@odata.nextLink`,
//!    bounded by `max_backfill` per folder) with every page staged under
//!    ONE snapshot id; a fresh `@odata.deltaLink`
//!    (`…/messages/delta?$deltaToken=latest`) is then requested per
//!    folder, written to `folders.{folder}.delta_link`, and one
//!    `SnapshotDone` carrying the same snapshot id reconciles and
//!    commits the cursor.
//! 3. **Steady state:** sweep each folder from its delta link, following
//!    `@odata.nextLink` pages; entries map to updated items,
//!    `{"@removed": …}` entries to explicit removals. Each folder's
//!    sweep ends with a new `@odata.deltaLink` committed atomically with
//!    its final batch. A folder without a link while other folders have
//!    one (it was added after the first snapshot) gets an incremental
//!    bounded backfill — no snapshot id, no reconcile, no deletions —
//!    followed by its latest delta link.
//!
//! Read state mirrors the provider: `isRead: false` arrives unread
//! locally, and reading stays local (read-only v1 — we never PATCH).
//!
//! Cursor (documented in the SDK):
//! `{ "folders": { "<folder>": { "delta_link": string? } } }`. A legacy
//! top-level `{ "delta_link": string? }` from the single-folder plugin is
//! used only for the legacy `folder` config and removed as soon as any
//! per-folder link is written.

pub mod html;
pub mod model;

use std::time::Duration;

use one_place_sdk::auth::{AuthPrompt, PluginContext};
use one_place_sdk::cursor::Cursor;
use one_place_sdk::item::ItemKey;
use one_place_sdk::{
    new_snapshot_id, Control, ControlMsg, Manifest, PluginError, PluginOutput, SourcePlugin,
    SyncBatch, SyncState,
};

use model::{DeviceCodeResponse, GraphOptions, RawMessage, TokenResponse};

const REFRESH_TOKEN_KEY: &str = "refresh_token";
/// Refresh when less than this remains (ms).
const EXPIRY_SLACK: u128 = 120_000;

/// Access token + expiry, held in run memory only.
struct Tokens {
    access: String,
    expires_at_ms: u128,
}

pub struct GraphMailPlugin;

#[async_trait::async_trait]
impl SourcePlugin for GraphMailPlugin {
    fn manifest(&self) -> Manifest {
        Manifest {
            id: "graph-mail",
            name: "Outlook (Microsoft Graph)",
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
            .parse::<GraphOptions>()
            .map_err(|e| PluginError::Config(format!("graph-mail: {e}")))?;
        if options.tenant_id.is_empty() || options.client_id.is_empty() {
            return Err(PluginError::Config(
                "graph-mail needs `tenant_id` and `client_id` \
                 (an Azure app registration, public client)"
                    .into(),
            ));
        }

        // --- Login (refresh silently, else the device-code flow). ---
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::NeedsAuth),
        })
        .await
        .ok();
        let mut tokens = ensure_tokens(&ctx, &mut control, &out, &options).await?;
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Syncing),
        })
        .await
        .ok();

        let mut cursor = ctx.cursor.clone();
        let folders = options.folder_list();
        let any_link = folders
            .iter()
            .any(|folder| delta_link_for(&cursor, folder, &options.folder).is_some());
        if !any_link {
            let snapshot_id =
                snapshot_all_folders(&ctx, &mut tokens, &options, &mut cursor, &out).await?;
            out.send(PluginOutput::SnapshotDone {
                instance: ctx.instance.clone(),
                snapshot_id,
                cursor: Some(cursor.clone()),
            })
            .await
            .ok();
        } else {
            delta_sweep(&ctx, &mut tokens, &options, &mut cursor, &out).await?;
        }
        out.send(PluginOutput::Status {
            instance: ctx.instance.clone(),
            status: one_place_sdk::SourceStatus::new(SyncState::Healthy),
        })
        .await
        .ok();

        // --- Steady state: delta polls + refreshes. ------------------
        let poll = Duration::from_secs(options.poll_secs.max(20));
        loop {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {
                    if let Err(e) =
                        delta_sweep(&ctx, &mut tokens, &options, &mut cursor, &out).await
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
                                delta_sweep(&ctx, &mut tokens, &options, &mut cursor, &out).await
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

// ---------------------------------------------------------------------------
// OAuth
// ---------------------------------------------------------------------------

/// Return fresh access tokens, by refresh grant where possible and the
/// device-code flow otherwise. Stores the refresh token in the
/// keychain (never in config or the database).
async fn ensure_tokens(
    ctx: &PluginContext,
    control: &mut Control,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
    options: &GraphOptions,
) -> Result<Tokens, PluginError> {
    let stored = ctx.secrets.get(REFRESH_TOKEN_KEY).ok().flatten();
    if let Some(refresh) = stored.filter(|t| !t.is_empty()) {
        match token_request(
            ctx,
            options,
            vec![
                ("grant_type", "refresh_token".to_owned()),
                ("refresh_token", refresh.clone()),
                ("client_id", options.client_id.clone()),
                ("scope", model::SCOPES.to_owned()),
            ],
        )
        .await
        {
            Ok(tokens) => {
                persist_refresh(ctx, &tokens)?;
                return Ok(access_tokens(tokens));
            }
            // An expired/revoked refresh token falls through to the
            // interactive flow; anything else is a transport problem.
            Err(e) if !matches!(e, PluginError::Auth(_)) => return Err(e),
            Err(_) => {
                tracing::info!("graph-mail: refresh token rejected; device-code flow");
            }
        }
    }
    device_code_flow(ctx, control, out, options).await
}

/// The device-code flow: prompt, poll, persist.
async fn device_code_flow(
    ctx: &PluginContext,
    control: &mut Control,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
    options: &GraphOptions,
) -> Result<Tokens, PluginError> {
    let device: DeviceCodeResponse = ctx
        .http
        .post(format!(
            "{}/{}/oauth2/v2.0/devicecode",
            options.auth_base.trim_end_matches('/'),
            options.tenant_id
        ))
        .form(&[
            ("client_id", options.client_id.as_str()),
            ("scope", model::SCOPES),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?
        .error_for_status()
        .map_err(|e| PluginError::Transport(format!("devicecode: {e}")))?
        .json()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;

    out.send(PluginOutput::Auth {
        instance: ctx.instance.clone(),
        prompt: AuthPrompt::DeviceCode {
            code: device.user_code.clone(),
            url: device.verification_uri.clone(),
        },
    })
    .await
    .ok();

    let interval = Duration::from_secs(device.interval.max(1));
    let form = |grant: &str| {
        vec![
            ("grant_type", grant.to_owned()),
            ("device_code", device.device_code.clone()),
            ("client_id", options.client_id.clone()),
            ("scope", model::SCOPES.to_owned()),
        ]
    };
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            msg = control.recv() => {
                match msg {
                    Some(ControlMsg::Shutdown) | None => {
                        return Err(PluginError::Other("shutdown during login".into()))
                    }
                    _ => continue,
                }
            }
        }
        match token_request(
            ctx,
            options,
            form("urn:ietf:params:oauth:grant-type:device_code"),
        )
        .await
        {
            Ok(tokens) => {
                persist_refresh(ctx, &tokens)?;
                return Ok(access_tokens(tokens));
            }
            Err(PluginError::Auth(detail)) if detail.contains("authorization_pending") => {
                continue;
            }
            Err(PluginError::Auth(detail)) if detail.contains("slow_down") => {
                tokio::time::sleep(interval).await;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

/// One token-endpoint POST (form encoded), mapping the standard error
/// body to `PluginError::Auth` carrying the OAuth error code.
async fn token_request(
    ctx: &PluginContext,
    options: &GraphOptions,
    form: Vec<(&str, String)>,
) -> Result<TokenResponse, PluginError> {
    let url = format!(
        "{}/{}/oauth2/v2.0/token",
        options.auth_base.trim_end_matches('/'),
        options.tenant_id
    );
    let response = ctx
        .http
        .post(&url)
        .form(&form)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;
    let status = response.status();
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;
    if !status.is_success() {
        let error = body
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("unknown_error");
        return Err(PluginError::Auth(error.to_owned()));
    }
    serde_json::from_value(body)
        .map_err(|e| PluginError::Transport(format!("token response decode: {e}")))
}

fn access_tokens(tokens: TokenResponse) -> Tokens {
    Tokens {
        access: tokens.access_token,
        expires_at_ms: now_ms() + u128::from(tokens.expires_in) * 1000,
    }
}

fn persist_refresh(ctx: &PluginContext, tokens: &TokenResponse) -> Result<(), PluginError> {
    if let Some(refresh) = tokens.refresh_token.as_deref().filter(|t| !t.is_empty()) {
        ctx.secrets
            .set(REFRESH_TOKEN_KEY, refresh)
            .map_err(|e| PluginError::Auth(e.to_string()))?;
    }
    Ok(())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Graph data
// ---------------------------------------------------------------------------

/// GET a Graph URL with the access token, refreshing once on 401.
async fn graph_get(
    ctx: &PluginContext,
    options: &GraphOptions,
    tokens: &mut Tokens,
    url: &str,
) -> Result<serde_json::Value, PluginError> {
    if now_ms() + EXPIRY_SLACK >= tokens.expires_at_ms {
        *tokens = refresh_access(ctx, options).await?;
    }
    let mut response = graph_get_raw(ctx, &tokens.access, url).await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        *tokens = refresh_access(ctx, options).await?;
        response = graph_get_raw(ctx, &tokens.access, url).await?;
    }
    let status = response.status();
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))?;
    match status {
        s if s.is_success() => Ok(body),
        reqwest::StatusCode::UNAUTHORIZED => {
            Err(PluginError::Auth("graph rejected the access token".into()))
        }
        reqwest::StatusCode::TOO_MANY_REQUESTS => Err(PluginError::RateLimit {
            retry_after: Some(Duration::from_secs(30)),
        }),
        s => Err(PluginError::Transport(format!("graph api: {s}"))),
    }
}

async fn graph_get_raw(
    ctx: &PluginContext,
    token: &str,
    url: &str,
) -> Result<reqwest::Response, PluginError> {
    ctx.http
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| PluginError::Transport(e.to_string()))
}

/// One silent refresh; non-auth failures bubble, auth failures tell
/// the caller to die (the supervisor restart re-runs the login flow).
async fn refresh_access(
    ctx: &PluginContext,
    options: &GraphOptions,
) -> Result<Tokens, PluginError> {
    let stored = ctx
        .secrets
        .get(REFRESH_TOKEN_KEY)
        .ok()
        .flatten()
        .ok_or_else(|| PluginError::Auth("no refresh token stored".into()))?;
    let tokens = token_request(
        ctx,
        options,
        vec![
            ("grant_type", "refresh_token".to_owned()),
            ("refresh_token", stored),
            ("client_id", options.client_id.clone()),
            ("scope", model::SCOPES.to_owned()),
        ],
    )
    .await?;
    persist_refresh(ctx, &tokens)?;
    Ok(access_tokens(tokens))
}

/// Percent-encode a Graph URL path segment (RFC 3986): every UTF-8
/// byte outside the unreserved set `A-Z a-z 0-9 - _ . ~` becomes
/// `%XX`. Configured folder names come from user config and may hold
/// spaces or non-ASCII (`My Folder`), which a raw interpolation turns
/// into an invalid URL and a failed whole-source sync. Only the URL
/// path is encoded — cursor keys (`folders.{folder}.delta_link`),
/// `item.folder`, removal scoping and log messages keep the raw name.
fn encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The folder-scoped messages URL with select + paging. The
/// `$expand=attachments(...)` is load-bearing: Graph returns an empty
/// `attachments` collection for a bare `$select` even when
/// `hasAttachments` is selected, so without the expand the item's
/// attachment metadata (§3 read-only mail reading) never arrives.
fn messages_url(options: &GraphOptions, folder: &str, top: usize) -> String {
    let folder = encode_path_segment(folder);
    format!(
        "{}/v1.0/me/mailFolders/{folder}/messages?$select=id,subject,body,from,receivedDateTime,isRead,webLink,conversationId,importance,toRecipients,ccRecipients,hasAttachments,sentDateTime&$expand=attachments($select=name,size,contentType,isInline)&$top={top}&$orderby=receivedDateTime desc",
        options.graph_base.trim_end_matches('/'),
    )
}

/// Per-message attachments URL (delta fallback: delta follow-on pages
/// come from Graph verbatim and may not carry our `$expand`, so when a
/// delta entry says `hasAttachments` but carries no metadata we fetch
/// it here — metadata only, never content).
fn attachments_url(options: &GraphOptions, message_id: &str) -> String {
    format!(
        "{}/v1.0/me/messages/{message_id}/attachments?$select=name,size,contentType,isInline",
        options.graph_base.trim_end_matches('/'),
    )
}

/// The folder's delta endpoint anchored now: the returned link starts the
/// next incremental sweep from this moment.
fn delta_latest_url(options: &GraphOptions, folder: &str) -> String {
    let folder = encode_path_segment(folder);
    format!(
        "{}/v1.0/me/mailFolders/{folder}/messages/delta?$deltaToken=latest",
        options.graph_base.trim_end_matches('/'),
    )
}

const LEGACY_DELTA_LINK: &str = "delta_link";

fn folder_delta_path(folder: &str) -> String {
    format!("folders.{folder}.delta_link")
}

/// The stored delta link for `folder`: its per-folder entry, else the
/// legacy top-level `delta_link` while `folder` is the configured legacy
/// `folder`.
fn delta_link_for(cursor: &Cursor, folder: &str, legacy_folder: &str) -> Option<String> {
    if let Some(link) = cursor.get_str(&folder_delta_path(folder)) {
        return Some(link.to_owned());
    }
    if folder == legacy_folder {
        return cursor.get_str(LEGACY_DELTA_LINK).map(str::to_owned);
    }
    None
}

/// Commit one folder's delta link into the cursor. The legacy
/// top-level link is dropped ONLY when writing the legacy folder's own
/// per-folder link (i.e. the folder `options.folder`): dropping it on
/// any folder's write would lose the legacy folder's delta position if
/// a link-less folder commits first (sweep order is config order) and
/// the process then crashes/errors before the legacy folder sweeps —
/// restart would find no legacy-folder link and skip every change
/// since the legacy position. While the legacy link still exists,
/// `delta_link_for` keeps serving it to the legacy folder.
fn set_folder_delta_link(cursor: &mut Cursor, folder: &str, legacy_folder: &str, link: &str) {
    cursor.set(&folder_delta_path(folder), link);
    if folder == legacy_folder {
        cursor.remove(LEGACY_DELTA_LINK);
    }
}

/// Decrement the snapshot page cap as pages land.
fn page_cap(page_size: usize, remaining: usize) -> usize {
    page_size.min(remaining.max(1))
}

/// Bounded backfill of one folder, up to `max_backfill` items. When
/// `snapshot_id` is `Some`, every page is staged under it (a full
/// snapshot); `None` emits incremental batches with no snapshot id (a
/// folder added after other folders already have delta links — no
/// reconcile, so nothing is deleted). Returns the item count emitted.
async fn backfill_folder(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    folder: &str,
    snapshot_id: Option<&str>,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<usize, PluginError> {
    let mut url = messages_url(
        options,
        folder,
        page_cap(options.page_size, options.max_backfill),
    );
    let mut fetched = 0usize;

    while fetched < options.max_backfill {
        let page = graph_get(ctx, options, tokens, &url).await?;
        let items: Vec<RawMessage> = page
            .get("value")
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| serde_json::from_value(e.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        if items.is_empty() {
            break;
        }
        fetched += items.len();
        let mapped: Vec<_> = items
            .iter()
            .map(|m| model::map_mail(&ctx.instance, folder, m))
            .collect();
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            snapshot_id.map(str::to_owned),
            mapped,
            Vec::new(),
            None,
        )
        .map_err(|e| PluginError::Config(e.to_string()))?;
        out.send(PluginOutput::Batch(batch)).await.ok();

        let next = page
            .get("@odata.nextLink")
            .and_then(|l| l.as_str())
            .map(str::to_owned);
        match next {
            Some(next) => url = next,
            None => break,
        }
    }
    Ok(fetched)
}

/// Delta entries with `hasAttachments=true` but no attachment metadata
/// (delta follow-on pages come from Graph verbatim and may not carry
/// our `$expand`) get a per-message attachments GET, merged before
/// mapping. The backfill path already expands inline and never needs
/// this. A failed fallback leaves the item with no attachments rather
/// than failing the sweep — attachment metadata is enrich-only, the
/// delta position still commits.
async fn enrich_delta_attachments(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    raw: &mut model::RawMessage,
) {
    if !raw.has_attachments || !raw.attachments.is_empty() {
        return;
    }
    let url = attachments_url(options, &raw.id);
    match graph_get(ctx, options, tokens, &url).await {
        Ok(page) => {
            let fetched: Vec<model::RawAttachment> = page
                .get("value")
                .and_then(|v| v.as_array())
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| serde_json::from_value(e.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            if !fetched.is_empty() {
                raw.attachments = fetched;
            }
        }
        Err(e) => {
            tracing::warn!(
                "graph-mail: attachments fallback for {} failed: {e}",
                raw.id
            );
        }
    }
}

/// The `$deltaToken=latest` link for one folder, anchored now: the
/// backfill that precedes it is the state at this moment, so the next
/// sweep only sees changes.
async fn latest_delta_link(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    folder: &str,
) -> Result<String, PluginError> {
    let page = graph_get(ctx, options, tokens, &delta_latest_url(options, folder)).await?;
    page.get("@odata.deltaLink")
        .and_then(|l| l.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            PluginError::Transport(format!(
                "delta?$deltaToken=latest for {folder} returned no deltaLink"
            ))
        })
}

/// Full snapshot across every configured folder under ONE snapshot id:
/// bounded backfill per folder, then a fresh delta link per folder in the
/// cursor (`folders.{folder}.delta_link`; the legacy top-level link is
/// removed). Returns the snapshot id so the caller's `SnapshotDone`
/// matches the staged pages (the ingestor skips reconcile for a Done with
/// no staging rows).
async fn snapshot_all_folders(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<String, PluginError> {
    let snapshot_id = new_snapshot_id();
    let mut staged = 0usize;
    for folder in options.folder_list() {
        staged += backfill_folder(ctx, tokens, options, &folder, Some(&snapshot_id), out).await?;
        let link = latest_delta_link(ctx, tokens, options, &folder).await?;
        set_folder_delta_link(cursor, &folder, &options.folder, &link);
    }
    if staged == 0 {
        // An all-empty mailbox stages no snapshot members, so the
        // ingestor's abandoned-snapshot guard ignores the SnapshotDone
        // and would never save the cursor. Commit the delta links with an
        // empty incremental batch instead (nothing to reconcile).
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
    Ok(snapshot_id)
}

/// One incremental sweep of `folder` starting at `start_link`. Updated
/// mail maps to items; `@removed` entries map to explicit removals. The
/// sweep's final page carries the next delta link, committed atomically
/// with that batch's cursor so a crash mid-sweep just replays.
async fn sweep_folder(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    folder: &str,
    start_link: &str,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let mut url = start_link.to_owned();
    loop {
        let page = graph_get(ctx, options, tokens, &url).await?;
        let entries = page
            .get("value")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut items = Vec::new();
        let mut removals = Vec::new();
        for entry in &entries {
            if entry.get("@removed").is_some() {
                if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                    removals.push(ItemKey::new(&ctx.instance, id));
                }
                continue;
            }
            if let Ok(mut raw) = serde_json::from_value::<RawMessage>(entry.clone()) {
                if raw.received().is_some() || raw.sent().is_some() {
                    enrich_delta_attachments(ctx, tokens, options, &mut raw).await;
                    items.push(model::map_mail(&ctx.instance, folder, &raw));
                }
            }
        }

        // The sweep's final page carries the next delta link; commit
        // it with this batch so a crash mid-sweep just replays.
        let next_delta = page
            .get("@odata.deltaLink")
            .and_then(|l| l.as_str())
            .map(str::to_owned);
        let next_page = page
            .get("@odata.nextLink")
            .and_then(|l| l.as_str())
            .map(str::to_owned);

        if !items.is_empty() || !removals.is_empty() || next_delta.is_some() {
            let committed = next_delta.as_deref().map(|link| {
                set_folder_delta_link(cursor, folder, &options.folder, link);
                cursor.clone()
            });
            // Removals are scoped to this folder: a message that just
            // moved into another configured folder was upserted by that
            // folder's sweep, and this folder's @removed must not delete
            // it globally (folders sweep in config order).
            let batch = SyncBatch::new(ctx.instance.clone(), None, items, removals, committed)
                .map_err(|e| PluginError::Config(e.to_string()))?
                .with_removal_folder(folder);
            out.send(PluginOutput::Batch(batch)).await.ok();
        }

        match next_page {
            Some(next) => url = next,
            None => return Ok(()),
        }
    }
}

/// Sync every configured folder sequentially.
///
/// When NO folder has a delta link this is a fresh start: one full
/// snapshot across all folders under one snapshot id, followed by one
/// `SnapshotDone` (reconcile + cursor commit). Otherwise each folder with
/// a link runs `sweep_folder`. A folder without a link while others have
/// one was added after the first snapshot: it gets an incremental bounded
/// backfill (no snapshot id, so no reconcile and no deletions) followed
/// by its latest delta link committed with an empty batch.
async fn delta_sweep(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let folders = options.folder_list();
    let links: Vec<Option<String>> = folders
        .iter()
        .map(|folder| delta_link_for(cursor, folder, &options.folder))
        .collect();

    if links.iter().all(|link| link.is_none()) {
        let snapshot_id = snapshot_all_folders(ctx, tokens, options, cursor, out).await?;
        out.send(PluginOutput::SnapshotDone {
            instance: ctx.instance.clone(),
            snapshot_id,
            cursor: Some(cursor.clone()),
        })
        .await
        .ok();
        return Ok(());
    }

    for (folder, link) in folders.iter().zip(links) {
        match link {
            Some(link) => {
                sweep_folder(ctx, tokens, options, folder, &link, cursor, out).await?;
            }
            None => {
                backfill_folder(ctx, tokens, options, folder, None, out).await?;
                let link = latest_delta_link(ctx, tokens, options, folder).await?;
                set_folder_delta_link(cursor, folder, &options.folder, &link);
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
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(folders: &[&str]) -> GraphOptions {
        serde_json::from_value(serde_json::json!({
            "tenant_id": "t-tenant",
            "client_id": "c-client",
            "graph_base": "https://graph.test",
            "folders": folders,
        }))
        .expect("options parse")
    }

    #[test]
    fn urls_are_folder_scoped() {
        let options = options(&["inbox"]);
        let messages = messages_url(&options, "sentitems", 7);
        assert!(
            messages
                .starts_with("https://graph.test/v1.0/me/mailFolders/sentitems/messages?$select="),
            "{messages}"
        );
        assert!(
            messages.contains("$expand=attachments($select=name,size,contentType,isInline)"),
            "backfill must request the expand — a bare $select returns empty \
             attachments from real Graph: {messages}"
        );
        assert!(messages.ends_with("&$top=7&$orderby=receivedDateTime desc"));
        assert_eq!(
            delta_latest_url(&options, "sentitems"),
            "https://graph.test/v1.0/me/mailFolders/sentitems/messages/delta?$deltaToken=latest"
        );
        assert_eq!(
            attachments_url(&options, "m-42"),
            "https://graph.test/v1.0/me/messages/m-42/attachments?$select=name,size,contentType,isInline"
        );
    }

    #[test]
    fn folder_url_segments_are_percent_encoded() {
        let options = options(&["inbox", "My Folder", "Überordner"]);

        // A space or non-ASCII in a configured folder must not break
        // the URL: the segment is percent-encoded, everything else in
        // the URL (host, query params) stays intact.
        let messages = messages_url(&options, "My Folder", 7);
        assert!(
            messages.starts_with(
                "https://graph.test/v1.0/me/mailFolders/My%20Folder/messages?$select="
            ),
            "{messages}"
        );
        assert!(
            messages.contains("$select=id,subject,body,from,receivedDateTime"),
            "query params survive encoding: {messages}"
        );
        assert!(
            messages.contains("$expand=attachments($select=name,size,contentType,isInline)"),
            "{messages}"
        );
        assert!(messages.ends_with("&$top=7&$orderby=receivedDateTime desc"));

        let non_ascii = messages_url(&options, "Überordner", 7);
        assert!(
            non_ascii.starts_with(
                "https://graph.test/v1.0/me/mailFolders/%C3%9Cberordner/messages?$select="
            ),
            "non-ASCII folder encoded as UTF-8 percent escapes: {non_ascii}"
        );
        assert!(
            non_ascii.ends_with("&$top=7&$orderby=receivedDateTime desc"),
            "{non_ascii}"
        );

        assert_eq!(
            delta_latest_url(&options, "My Folder"),
            "https://graph.test/v1.0/me/mailFolders/My%20Folder/messages/delta?$deltaToken=latest"
        );
        assert_eq!(
            delta_latest_url(&options, "Überordner"),
            "https://graph.test/v1.0/me/mailFolders/%C3%9Cberordner/messages/delta?$deltaToken=latest"
        );

        // Plain names and unreserved characters pass through raw.
        assert_eq!(
            delta_latest_url(&options, "inbox"),
            "https://graph.test/v1.0/me/mailFolders/inbox/messages/delta?$deltaToken=latest"
        );
        assert!(
            messages_url(&options, "a-b_c.~z", 3).contains("/mailFolders/a-b_c.~z/messages?"),
            "RFC 3986 unreserved characters stay unencoded"
        );

        // The RAW folder still keys the cursor path.
        assert_eq!(
            folder_delta_path("My Folder"),
            "folders.My Folder.delta_link"
        );
    }

    #[test]
    fn delta_link_for_reads_per_folder_then_legacy_for_legacy_folder() {
        let mut cursor = Cursor::new();
        cursor.set(LEGACY_DELTA_LINK, "legacy-inbox");

        assert_eq!(
            delta_link_for(&cursor, "inbox", "inbox").as_deref(),
            Some("legacy-inbox"),
            "legacy top-level link migrates for the legacy configured folder"
        );
        assert_eq!(
            delta_link_for(&cursor, "sentitems", "inbox"),
            None,
            "other folders never borrow the legacy link"
        );

        cursor.set("folders.inbox.delta_link", "inbox-link");
        assert_eq!(
            delta_link_for(&cursor, "inbox", "inbox").as_deref(),
            Some("inbox-link"),
            "per-folder entry wins over the legacy link"
        );
    }

    #[test]
    fn set_folder_delta_link_writes_per_folder_and_drops_legacy() {
        let mut cursor = Cursor::new();
        cursor.set(LEGACY_DELTA_LINK, "legacy");
        cursor.set("folders.sentitems.delta_link", "sent-link");

        set_folder_delta_link(&mut cursor, "inbox", "inbox", "inbox-link");

        assert_eq!(
            cursor.get_str("folders.inbox.delta_link"),
            Some("inbox-link")
        );
        assert_eq!(
            cursor.get_str("folders.sentitems.delta_link"),
            Some("sent-link")
        );
        assert!(
            cursor.get("delta_link").is_none(),
            "legacy top-level link removed when the legacy folder's link is written"
        );
    }

    #[test]
    fn set_folder_delta_link_for_other_folder_keeps_legacy_until_legacy_writes() {
        let mut cursor = Cursor::new();
        cursor.set(LEGACY_DELTA_LINK, "legacy-inbox");

        // A link-less folder ordered BEFORE the legacy folder commits
        // first. The legacy link must survive so a crash/error before
        // the legacy folder's own commit cannot lose its position.
        set_folder_delta_link(&mut cursor, "sentitems", "inbox", "sent-link");

        assert_eq!(
            cursor.get_str("folders.sentitems.delta_link"),
            Some("sent-link")
        );
        assert_eq!(
            cursor.get_str(LEGACY_DELTA_LINK),
            Some("legacy-inbox"),
            "legacy inbox position survives a non-legacy folder's commit"
        );
        assert_eq!(
            delta_link_for(&cursor, "inbox", "inbox").as_deref(),
            Some("legacy-inbox"),
            "restart still resolves the legacy folder from the top-level link"
        );

        // Once the legacy folder itself commits, the top-level link goes.
        set_folder_delta_link(&mut cursor, "inbox", "inbox", "inbox-link");
        assert_eq!(
            cursor.get_str("folders.inbox.delta_link"),
            Some("inbox-link")
        );
        assert!(
            cursor.get_str(LEGACY_DELTA_LINK).is_none(),
            "legacy link dropped once the legacy folder has its own link"
        );
    }
}
