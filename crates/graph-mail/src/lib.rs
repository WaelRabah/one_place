//! Microsoft Graph mail plugin (plan steps 14–15): OAuth 2.0 device-code
//! login (delegated `Mail.Read`, refresh token in the keychain) and a
//! delta-query sync of one mail folder.
//!
//! Sync shape:
//!
//! 1. **Auth.** A refresh token in the keychain renews the access
//!    token silently; without one (or after `invalid_grant`) the plugin
//!    runs the device-code flow: the user gets a code + login URL via
//!    [`AuthPrompt::DeviceCode`], the plugin polls the token endpoint
//!    until the login lands, then stores the refresh token.
//! 2. **First run (no `delta_link` cursor):** snapshot. Page through
//!    `/me/mailFolders/{folder}/messages` (`$top`, `@odata.nextLink`,
//!    bounded by `max_backfill`) with every page staged under one
//!    snapshot id, then request a fresh `@odata.deltaLink`
//!    (`…/messages/delta?$deltaToken=latest`) and commit it with
//!    `SnapshotDone`.
//! 3. **Steady state:** GET the `@odata.deltaLink`, follow
//!    `@odata.nextLink` pages; entries map to updated items,
//!    `{"@removed": …}` entries to explicit removals. The sweep ends
//!    with a new `@odata.deltaLink`, committed with the final batch.
//!
//! Read state mirrors the provider: `isRead: false` arrives unread
//! locally, and reading stays local (read-only v1 — we never PATCH).
//!
//! Cursor (documented in the SDK): `{ "delta_link": string? }`.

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
        if cursor.get_str("delta_link").is_none() {
            snapshot(&ctx, &mut tokens, &options, &mut cursor, &out).await?;
            out.send(PluginOutput::SnapshotDone {
                instance: ctx.instance.clone(),
                snapshot_id: new_snapshot_id(),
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

/// The folder-scoped messages URL with select + paging.
fn messages_url(options: &GraphOptions, top: usize) -> String {
    format!(
        "{}/v1.0/me/mailFolders/{}/messages?$select=id,subject,body,from,receivedDateTime,isRead,webLink,conversationId,importance&$top={top}&$orderby=receivedDateTime desc",
        options.graph_base.trim_end_matches('/'),
        options.folder
    )
}

/// Decrement the snapshot page cap as pages land.
fn page_cap(page_size: usize, remaining: usize) -> usize {
    page_size.min(remaining.max(1))
}

/// Initial snapshot: bounded backfill of the folder, then a fresh
/// delta link for the incremental path.
async fn snapshot(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let snapshot_id = one_place_sdk::new_snapshot_id();
    let mut url = messages_url(options, page_cap(options.page_size, options.max_backfill));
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
            .map(|m| model::map_mail(&ctx.instance, m))
            .collect();
        let batch = SyncBatch::new(
            ctx.instance.clone(),
            Some(snapshot_id.clone()),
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

    // A delta link anchored *now*: the backfill above is already the
    // state at this moment, so the next sweep only sees changes.
    let delta_start = format!(
        "{}/v1.0/me/mailFolders/{}/messages/delta?$deltaToken=latest",
        options.graph_base.trim_end_matches('/'),
        options.folder
    );
    let page = graph_get(ctx, options, tokens, &delta_start).await?;
    let delta_link = page
        .get("@odata.deltaLink")
        .and_then(|l| l.as_str())
        .ok_or_else(|| {
            PluginError::Transport("delta?$deltaToken=latest returned no deltaLink".into())
        })?
        .to_owned();
    cursor.set("delta_link", delta_link);
    Ok(())
}

/// One incremental sweep from the cursor's delta link. Updated mail
/// maps to items; `@removed` entries map to explicit removals.
async fn delta_sweep(
    ctx: &PluginContext,
    tokens: &mut Tokens,
    options: &GraphOptions,
    cursor: &mut Cursor,
    out: &tokio::sync::mpsc::Sender<PluginOutput>,
) -> Result<(), PluginError> {
    let Some(mut url) = cursor.get_str("delta_link").map(str::to_owned) else {
        // No cursor (fresh restart after a store wipe): the supervisor
        // restart path snapshots instead; here, do it now.
        return snapshot(ctx, tokens, options, cursor, out).await;
    };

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
            if let Ok(raw) = serde_json::from_value::<RawMessage>(entry.clone()) {
                if raw.received().is_some() {
                    items.push(model::map_mail(&ctx.instance, &raw));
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
            if let Some(link) = &next_delta {
                cursor.set("delta_link", link.clone());
            }
            let batch = SyncBatch::new(
                ctx.instance.clone(),
                None,
                items,
                removals,
                next_delta.is_some().then(|| cursor.clone()),
            )
            .map_err(|e| PluginError::Config(e.to_string()))?;
            out.send(PluginOutput::Batch(batch)).await.ok();
        }

        match next_page {
            Some(next) => url = next,
            None => return Ok(()),
        }
    }
}
