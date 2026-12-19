//! Wire types for the Slack Web API and their mapping into the
//! normalized `Item` vocabulary.

use chrono::{DateTime, TimeZone, Utc};
use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
use serde::Deserialize;

/// `GET /api/auth.test`
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AuthTest {
    pub ok: bool,
    pub url: String,
    pub user: String,
    pub user_id: String,
    pub team: String,
}

/// One element of `GET /api/conversations.list`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawChannel {
    pub id: String,
    pub name: Option<String>,
    #[serde(default)]
    pub is_archived: bool,
    #[serde(default)]
    pub is_im: bool,
    /// For DMs: the other user.
    #[serde(default)]
    pub user: Option<String>,
    /// `mpim`/`group`/`channel`…
    #[serde(default)]
    pub channel_type: Option<String>,
    /// Group-DM (`mpim`) members; present on some list payloads.
    #[serde(default)]
    pub members: Vec<String>,
    /// Number of members (group DMs carry this when `members` is omitted).
    #[serde(default)]
    pub num_members: Option<u32>,
}

/// One element of `GET /api/conversations.history` / `replies`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawMessage {
    pub ts: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub thread_ts: Option<String>,
    #[serde(default)]
    pub reply_count: u32,
    /// Bot messages carry bot_id instead.
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub subtype: Option<String>,
    /// Socket Mode events carry it on the message itself (`im`,
    /// `channel`, `mpim`).
    #[serde(default)]
    pub channel_type: Option<String>,
    /// Files attached by `file_share` (and plain) messages.
    #[serde(default)]
    pub files: Vec<RawFile>,
    /// Legacy attachments (bot/app messages).
    #[serde(default)]
    pub attachments: Vec<RawAttachment>,
    /// Block Kit blocks; text is extracted for the body when the plain
    /// `text` is empty (or absent), and appended when both exist.
    #[serde(default)]
    pub blocks: Vec<RawBlock>,
    /// Reactions on the message.
    #[serde(default)]
    pub reactions: Vec<RawReaction>,
    /// Present once the message has been edited.
    #[serde(default)]
    pub edited: Option<RawEdited>,
    /// `pinned_item` subtype: the pinned message's ts.
    #[serde(default)]
    pub pinned_to: Option<String>,
}

/// One file in a message's `files[]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawFile {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub url_private: Option<String>,
    #[serde(default)]
    pub mimetype: Option<String>,
    #[serde(default)]
    pub filetype: Option<String>,
}

impl RawFile {
    /// Display title: `title`, else `name`, else a generic label.
    pub fn display_title(&self) -> String {
        match (&self.title, &self.name) {
            (Some(t), _) if !t.is_empty() => t.clone(),
            (_, Some(n)) if !n.is_empty() => n.clone(),
            _ => "file".into(),
        }
    }
}

/// One element of a message's `attachments[]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawAttachment {
    #[serde(default)]
    pub fallback: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

/// One Block Kit block. Only `type` and the handful of text-bearing
/// fields are read; unknown shapes degrade to empty text rather than a
/// decode error (`section`/`header` both carry their text under the
/// `text` key; `rich_text`/`context`/`actions` under `elements`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawBlock {
    #[serde(default, rename = "type")]
    pub block_type: String,
    /// `section`/`header` text object.
    #[serde(default)]
    pub text: Option<RawTextObject>,
    /// `section` field text objects.
    #[serde(default)]
    pub fields: Vec<RawTextObject>,
    /// `rich_text`/`context`/`actions` elements.
    #[serde(default)]
    pub elements: Vec<RawBlockElement>,
}

/// A Block Kit text object (`{type, text}`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawTextObject {
    #[serde(default, rename = "type")]
    pub object_type: String,
    #[serde(default)]
    pub text: String,
}

/// One Block Kit element (`rich_text_section`, `rich_text_list`,
/// `button`, `link`, …). Nested element arrays are flattened
/// recursively. `text` is a raw value because its shape varies by
/// element type (object on sections/buttons, plain string on links) —
/// a typed field here would fail the whole message decode on a link.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawBlockElement {
    #[serde(default, rename = "type")]
    pub element_type: String,
    #[serde(default)]
    pub text: Option<serde_json::Value>,
    /// `link` element target.
    #[serde(default)]
    pub url: Option<String>,
    /// `rich_text_list` items / section children.
    #[serde(default)]
    pub elements: Vec<RawBlockElement>,
    /// `user` element target (`rich_text_section` mentions).
    #[serde(default)]
    pub user_id: Option<String>,
    /// `channel` element target (`rich_text_section` channel links).
    #[serde(default)]
    pub channel_id: Option<String>,
    /// `emoji` element name (without the colons).
    #[serde(default)]
    pub name: Option<String>,
    /// `broadcast` element range (`here`/`channel`/`everyone`).
    #[serde(default)]
    pub range: Option<String>,
}

/// One element of a message's `reactions[]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawReaction {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub count: u32,
    #[serde(default)]
    pub users: Vec<String>,
}

/// The `edited` stamp on a message.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawEdited {
    #[serde(default)]
    pub ts: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
}

/// One element of `GET /api/users.list`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RawMember {
    pub id: String,
    pub profile: RawProfile,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub is_bot: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawProfile {
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub real_name: String,
}

impl RawMember {
    /// A name fit for the rail: display name, else real name, else id.
    pub fn display(&self) -> String {
        let name = if !self.profile.display_name.is_empty() {
            self.profile.display_name.clone()
        } else if !self.profile.real_name.is_empty() {
            self.profile.real_name.clone()
        } else {
            self.id.clone()
        };
        if self.is_bot {
            format!("{name} (bot)")
        } else {
            name
        }
    }
}

/// Typed `[sources.X]` options.
#[derive(Debug, Clone, Deserialize)]
pub struct SlackOptions {
    /// API base, overridable for tests and proxies. Default
    /// `https://slack.com`.
    #[serde(default = "default_base_url")]
    pub base_url: String,
    /// Poll cadence in seconds; default 60, floor 20 (Slack tier limits).
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
    /// How many non-DM channels to enumerate per sync; default 100.
    #[serde(default = "default_max_channels")]
    pub max_channels: usize,
    /// Users cached per identity refresh; default 1000.
    #[serde(default = "default_max_users")]
    pub max_users: usize,
    /// Cap on messages fetched per channel during the initial backfill
    /// (default 1000). The backfill pages `conversations.history` by 200
    /// until this budget is exhausted or the channel's history runs out;
    /// the per-channel watermark is then the newest ts actually fetched,
    /// so anything older is simply not backfilled (accounting balances:
    /// later deltas resume from that watermark). Delta polls are *not*
    /// bounded by this — they page until the watermark is caught up.
    /// Values are clamped to `1..=10_000` at use (see `history_limit()`).
    #[serde(default = "default_history_limit")]
    pub history_limit: usize,
    /// Run Socket Mode (live websocket) alongside the Web API poll;
    /// requires an app-level token (xapp-…) in the keychain under
    /// `app_token`. Default false.
    #[serde(default)]
    pub socket_mode: bool,
}

fn default_base_url() -> String {
    "https://slack.com".to_owned()
}

fn default_poll_secs() -> u64 {
    60
}

fn default_max_channels() -> usize {
    100
}

fn default_max_users() -> usize {
    1000
}

fn default_history_limit() -> usize {
    1000
}

impl Default for SlackOptions {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            poll_secs: default_poll_secs(),
            max_channels: default_max_channels(),
            max_users: default_max_users(),
            history_limit: default_history_limit(),
            socket_mode: false,
        }
    }
}

impl SlackOptions {
    /// The effective backfill budget per channel: the configured
    /// `history_limit` clamped to `1..=10_000`, so a zero/typo value can
    /// neither disable backfill silently nor page without bound.
    pub fn history_limit(&self) -> usize {
        self.history_limit.clamp(1, 10_000)
    }
}

/// Slack timestamps are unix epochs as `"1712345678.012345"` strings.
pub fn ts_to_datetime(ts: &str) -> Option<DateTime<Utc>> {
    let (secs, micros) = ts.split_once('.')?;
    let secs: i64 = secs.parse().ok()?;
    let micros: u32 = format!("{micros:0<6}").parse().ok()?;
    Utc.timestamp_opt(secs, micros).single()
}

/// Continuous ts for watermarks.
pub fn ts_to_f64(ts: &str) -> Option<f64> {
    ts.parse().ok()
}

/// Map one raw message to an item. `new_arrival` marks items fetched
/// *after* the established watermark: the provider carries no per-message
/// read state, so messages newer than the watermark arrive unread
/// locally and are then read here (ADR 0002) — except messages we
/// authored ourselves, which are read by definition.
#[allow(clippy::too_many_arguments)]
pub fn map_message(
    instance: &str,
    channel: &RawChannel,
    message: &RawMessage,
    identities: &std::collections::HashMap<String, String>,
    own_user_id: &str,
    team_url: &str,
    new_arrival: bool,
) -> Item {
    // Mention detection spans the plain text AND the extracted block
    // text (rich_text user/broadcast elements render to the same tokens
    // there), and covers both the bare `<@U0>` form and the label form
    // `<@U0|label>` the renderer resolves.
    let block_text = extract_block_text(&message.blocks);
    let mention = [format!("<@{own_user_id}>"), format!("<@{own_user_id}|")]
        .iter()
        .any(|token| message.text.contains(token.as_str()) || block_text.contains(token.as_str()))
        || message.text.contains("<!here")
        || message.text.contains("<!channel")
        || block_text.contains("<!here")
        || block_text.contains("<!channel");
    let self_message = message.user.as_deref() == Some(own_user_id);
    let dm_like = is_dm_like(channel, message);
    let kind = if mention {
        EventKind::Mention
    } else {
        EventKind::Message
    };
    let mut item = Item::new(
        ItemKey::new(instance, format!("{}:{}", channel.id, message.ts)),
        kind,
    );
    let actor_id = message.user.clone().or_else(|| message.bot_id.clone());
    item.actor = actor_id
        .as_deref()
        .and_then(|id| identities.get(id))
        .cloned()
        .or(actor_id)
        .unwrap_or_else(|| "slack".into());
    // Deep link: https://team.slack.com/archives/C123/p1712345678012345
    item.url = Some(format!(
        "{}/archives/{}/p{}",
        team_url.trim_end_matches('/'),
        channel.id,
        message.ts.replace('.', "")
    ));
    item.conversation_id = Some(channel.id.clone());
    item.context_label = Some(conversation_label(channel, message, identities));
    let body_text = assemble_body(message, identities);
    let first_line = body_text.lines().next().unwrap_or_default();
    item.title = subtype_title(message, channel, identities, first_line)
        .unwrap_or_else(|| first_line.chars().take(80).collect());
    item.body = Body::markdown(body_text);
    // Thread semantics stay exactly as before (only an explicit
    // `thread_ts` groups replies): a parent with `reply_count > 0` but
    // no `thread_ts` remains a standalone item whose `native_id`
    // (channel:ts) is still the thread key downstream — the store's
    // `thread_for` falls back to `native_id` when `thread_id` is NULL,
    // and replies fetched via `conversations.replies` carry
    // `thread_ts = parent.ts`, so the parent is found both ways.
    item.thread_id = message
        .thread_ts
        .clone()
        .map(|thread| format!("{}:{}", channel.id, thread));
    item.thread_order = ts_to_f64(&message.ts).map(|f| (f * 1_000_000.0) as i64);
    item.occurred_at = ts_to_datetime(&message.ts).unwrap_or_else(Utc::now);
    // Our own messages are read by definition (we wrote them); nothing
    // else about `new_arrival` changes: other backfill still arrives
    // read, and other new arrivals still arrive unread (ADR 0002).
    item.source_unread = new_arrival && !self_message;
    item.attention = (mention || dm_like) && !self_message;
    item
}

/// Is this conversation DM-like (attention-grabbing like a 1:1)?
/// True for `im` (list `is_im` or a socket `channel_type` of `im`)
/// and for group DMs (`mpim`), which are just as personal as DMs.
/// `group` (private channels) are *not* DM-like.
fn is_dm_like(channel: &RawChannel, message: &RawMessage) -> bool {
    channel.is_im
        || matches!(channel.channel_type.as_deref(), Some("im") | Some("mpim"))
        || matches!(message.channel_type.as_deref(), Some("im") | Some("mpim"))
}

/// The one label implementation shared by the Web-API path (known
/// `RawChannel` from `conversations.list`) and the Socket Mode path
/// (channel synthesized in `socket.rs`, whose `channel_type` comes
/// from the event message when the cache misses):
///
/// - channels/groups: `#name` (id fallback)
/// - DMs (`im`): the other user's display name via the identity cache
///   (user-id fallback, then `dm`)
/// - group DMs (`mpim`): member display names joined with `, ` when
///   members are known, else `#name`, else the id
fn conversation_label_for(
    id: &str,
    name: Option<&str>,
    channel_type: Option<&str>,
    is_im: bool,
    user: Option<&str>,
    members: &[String],
    identities: &std::collections::HashMap<String, String>,
) -> String {
    let display = |uid: &str| -> String {
        identities
            .get(uid)
            .cloned()
            .unwrap_or_else(|| uid.to_owned())
    };
    if is_im || channel_type == Some("im") {
        // 1:1 DM: name the other user.
        return match user {
            Some(uid) => display(uid),
            None => "dm".into(),
        };
    }
    if channel_type == Some("mpim") {
        // Group DM: member names when we have them, else #name/id.
        if !members.is_empty() {
            return members
                .iter()
                .map(|m| display(m))
                .collect::<Vec<_>>()
                .join(", ");
        }
        return match name {
            Some(n) if !n.is_empty() => format!("#{n}"),
            _ => id.to_owned(),
        };
    }
    match name {
        Some(n) if !n.is_empty() => format!("#{n}"),
        _ => id.to_owned(),
    }
}

/// The conversation label for one mapped message, threading both
/// sources of channel context: the (possibly cached) `RawChannel`
/// from the Web-API enumeration and the `channel_type` carried on
/// socket events. The channel's own metadata wins; the message's
/// `channel_type` only fills gaps the channel doesn't answer (unknown
/// channels from the socket path, synthesized with a guessed type).
fn conversation_label(
    channel: &RawChannel,
    message: &RawMessage,
    identities: &std::collections::HashMap<String, String>,
) -> String {
    // A synthesized channel (socket cache miss) carries no name/user;
    // its channel_type was derived from the message anyway. Prefer the
    // richer source: if the channel has no type but the message does,
    // use the message's.
    let channel_type = channel
        .channel_type
        .as_deref()
        .or(message.channel_type.as_deref());
    conversation_label_for(
        &channel.id,
        channel.name.as_deref(),
        channel_type,
        channel.is_im,
        channel.user.as_deref(),
        &channel.members,
        identities,
    )
}

/// Title for subtype messages, derived from whatever fields the
/// subtype carries so no row renders with an empty title. `None` for
/// plain messages (the caller falls back to the body's first line).
fn subtype_title(
    message: &RawMessage,
    channel: &RawChannel,
    identities: &std::collections::HashMap<String, String>,
    first_line: &str,
) -> Option<String> {
    let where_ = conversation_label(channel, message, identities);
    match message.subtype.as_deref() {
        // `group_*` are the private-channel twins of `channel_*`.
        Some("channel_join" | "group_join") => Some(format!("{where_}: joined")),
        Some("channel_leave" | "group_leave") => Some(format!("{where_}: left")),
        Some("channel_name" | "group_name") => Some(format!("{where_}: renamed")),
        Some("channel_topic" | "group_topic") => {
            if first_line.is_empty() {
                let topic = render_mrkdwn(&message.text, identities);
                let topic = topic.trim();
                if topic.is_empty() {
                    Some(format!("{where_}: topic changed"))
                } else {
                    Some(format!(
                        "{where_}: topic: {}",
                        topic.chars().take(60).collect::<String>()
                    ))
                }
            } else {
                None
            }
        }
        Some("channel_purpose" | "group_purpose") => Some(format!("{where_}: purpose changed")),
        Some("channel_archive" | "group_archive") => Some(format!("{where_}: archived")),
        Some("channel_unarchive" | "group_unarchive") => Some(format!("{where_}: unarchived")),
        Some("file_share") => {
            // The body's first line already lists files; use it via the
            // caller's fallback unless the share carries no files at all.
            if message.files.is_empty() && first_line.is_empty() {
                Some("shared a file".into())
            } else {
                None
            }
        }
        Some("pinned_item") => {
            let pinned = message
                .pinned_to
                .clone()
                .unwrap_or_else(|| message.ts.clone());
            Some(format!("pinned a message ({pinned})"))
        }
        Some("message_deleted") => Some("(message deleted)".into()),
        Some("bot_message") => {
            if first_line.is_empty() {
                Some("bot message".into())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Render Slack mrkdwn into plain Markdown the host can display.
/// Pure (identity lookup is the only external input); anything
/// unrecognized passes through verbatim.
pub fn render_mrkdwn(text: &str, identities: &std::collections::HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end_offset) = rest.find('>') else {
            out.push_str(rest);
            return out;
        };
        let inner = &rest[1..end_offset];
        out.push_str(&render_token(inner, identities));
        rest = &rest[end_offset + 1..];
    }
    out.push_str(rest);
    out
}

/// Render one `<…>` token's inner text (angle brackets stripped).
fn render_token(inner: &str, identities: &std::collections::HashMap<String, String>) -> String {
    // User mention: @U123 or @U123|label. Identity cache wins; an
    // unknown user still renders from the token's own label
    // (`<@U999|wael>` -> `@wael`) instead of discarding it for the id.
    if let Some(body) = inner.strip_prefix('@') {
        let (id, label) = body.split_once('|').unwrap_or((body, ""));
        let name = identities
            .get(id)
            .map(|n| n.as_str())
            .filter(|n| !n.is_empty())
            .or(if label.is_empty() { None } else { Some(label) })
            .unwrap_or(id);
        return format!("@{name}");
    }
    // Channel link: #C123, #C123|general, or #C123| (empty label ->
    // the id, pipe dropped).
    if let Some(body) = inner.strip_prefix('#') {
        return match body.split_once('|') {
            Some((_, label)) if !label.is_empty() => format!("#{label}"),
            Some((id, _)) => format!("#{id}"),
            _ => format!("#{body}"),
        };
    }
    // Broadcasts: !channel / !here / !everyone
    if let Some(body) = inner.strip_prefix('!') {
        match body {
            "channel" => return "@channel".into(),
            "here" => return "@here".into(),
            "everyone" => return "@everyone".into(),
            _ => {}
        }
        // !subteam^S123|@eng -> @eng (label, else the id)
        if let Some(rest) = body.strip_prefix("subteam^") {
            return match rest.split_once('|') {
                Some((_, label)) if !label.is_empty() => label.to_owned(),
                _ => rest.to_owned(),
            };
        }
        // !date^ts^fmt|fallback -> fallback; without a fallback, the
        // date itself (YYYY-MM-DD) instead of the raw token.
        if let Some(rest) = body.strip_prefix("date^") {
            return match rest.rsplit_once('|') {
                Some((_, fallback)) => fallback.to_owned(),
                None => {
                    // Date tokens carry integer seconds (no micros part),
                    // so `ts_to_datetime` (which splits on `.`) would miss.
                    let ts = rest.split('^').next().unwrap_or_default();
                    let dt = ts_to_datetime(ts).or_else(|| {
                        ts.parse::<i64>()
                            .ok()
                            .and_then(|secs| Utc.timestamp_opt(secs, 0).single())
                    });
                    match dt {
                        Some(dt) => dt.format("%Y-%m-%d").to_string(),
                        None => body.to_owned(),
                    }
                }
            };
        }
        return format!("<!{body}>");
    }
    // URL: https://x|label -> [label](https://x); bare -> the URL.
    if inner.contains("://") {
        return match inner.split_once('|') {
            Some((url, label)) if !label.is_empty() => format!("[{label}]({url})"),
            _ => inner.to_owned(),
        };
    }
    // Email: mailto:addr|label -> [label](mailto:addr); bare -> addr.
    if let Some(addr) = inner.strip_prefix("mailto:") {
        return match addr.split_once('|') {
            Some((addr, label)) if !label.is_empty() => {
                format!("[{label}](mailto:{addr})")
            }
            _ => addr.to_owned(),
        };
    }
    // Anything else: keep verbatim.
    format!("<{inner}>")
}

/// Extract plain text from Block Kit blocks/elements: `section` and
/// `header` text, `section` fields, and `rich_text` trees (sections,
/// lists, quotes — nested element arrays flattened recursively).
/// Unknown block/element types contribute their text fields when
/// present. Lines are joined with `\n`; empty pieces are skipped.
pub fn extract_block_text(blocks: &[RawBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        collect_block_text(block, &mut parts);
    }
    parts.join("\n")
}

fn collect_block_text(block: &RawBlock, parts: &mut Vec<String>) {
    if let Some(text) = &block.text {
        push_non_empty(parts, &text.text);
    }
    for field in &block.fields {
        push_non_empty(parts, &field.text);
    }
    for element in &block.elements {
        collect_element_text(element, parts);
    }
}

fn collect_element_text(element: &RawBlockElement, parts: &mut Vec<String>) {
    // Token-bearing rich_text elements: render to mrkdwn tokens so the
    // downstream render_mrkdwn (and mention detection) see them exactly
    // like inline text mentions.
    match element.element_type.as_str() {
        "user" => {
            if let Some(id) = element.user_id.as_deref().filter(|id| !id.is_empty()) {
                parts.push(format!("<@{id}>"));
            }
        }
        "channel" => {
            if let Some(id) = element.channel_id.as_deref().filter(|id| !id.is_empty()) {
                parts.push(format!("<#{id}>"));
            }
        }
        "emoji" => {
            if let Some(name) = element.name.as_deref().filter(|n| !n.is_empty()) {
                parts.push(format!(":{name}:"));
            }
        }
        "broadcast" => {
            if let Some(range) = element.range.as_deref().filter(|r| !r.is_empty()) {
                parts.push(format!("<!{range}>"));
            }
        }
        _ => {}
    }
    // Leaf text: object {text} or bare string (link elements).
    if let Some(value) = &element.text {
        if let Some(s) = value.as_str() {
            push_non_empty(parts, s);
        } else if let Some(obj) = value.as_object() {
            if let Some(s) = obj.get("text").and_then(|t| t.as_str()) {
                push_non_empty(parts, s);
            }
        }
    }
    if let Some(url) = &element.url {
        // Link elements: prefer the label already pushed above; a bare
        // url with no label still deserves a mention.
        if element.text.is_none() {
            push_non_empty(parts, url);
        }
    }
    for child in &element.elements {
        collect_element_text(child, parts);
    }
}

fn push_non_empty(parts: &mut Vec<String>, text: &str) {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
}

/// Assemble the Markdown body for one message: rendered text (plain
/// `text`, plus extracted block text when present), file lines,
/// attachment sections, a reactions footer, and the `(edited)`
/// marker. Never empty for any subtype we map: `message_deleted`
/// renders `(message deleted)`, and any other message with no other
/// content falls back to its subtype (or a generic placeholder).
fn assemble_body(
    message: &RawMessage,
    identities: &std::collections::HashMap<String, String>,
) -> String {
    let mut sections: Vec<String> = Vec::new();

    let rendered = render_mrkdwn(message.text.trim(), identities);
    if !rendered.trim().is_empty() {
        sections.push(rendered.trim().to_owned());
    }
    let block_text = extract_block_text(&message.blocks);
    if !block_text.trim().is_empty() {
        let block_rendered = render_mrkdwn(block_text.trim(), identities);
        if block_rendered.trim() != rendered.trim() {
            sections.push(block_rendered);
        }
    }

    if !message.files.is_empty() {
        let mut lines = Vec::new();
        for file in &message.files {
            let title = file.display_title();
            match &file.url_private {
                Some(url) if !url.is_empty() => lines.push(format!("📎 {title} — {url}")),
                _ => lines.push(format!("📎 {title}")),
            }
        }
        sections.push(lines.join("\n"));
    }

    for attachment in &message.attachments {
        push_attachment_section(&mut sections, attachment, identities);
    }

    if !message.reactions.is_empty() {
        let footer = message
            .reactions
            .iter()
            .filter(|r| !r.name.is_empty())
            .map(|r| format!(":{}: ×{}", r.name, r.count))
            .collect::<Vec<_>>()
            .join("  ");
        if !footer.is_empty() {
            sections.push(footer);
        }
    }

    if message.edited.is_some() {
        sections.push("(edited)".into());
    }

    let body = sections.join("\n\n");
    if !body.trim().is_empty() {
        return body;
    }
    // No content at all: still never emit an empty body.
    match message.subtype.as_deref() {
        Some("message_deleted") => "(message deleted)".into(),
        Some("file_share") => {
            if message.files.is_empty() {
                "📎 file".into()
            } else {
                // Unreachable today (files always add a section), but
                // keep the guarantee if assembly ever changes.
                message
                    .files
                    .iter()
                    .map(|f| format!("📎 {}", f.display_title()))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        Some(other) => format!("({other})"),
        None => "(no text)".into(),
    }
}

fn push_attachment_section(
    sections: &mut Vec<String>,
    attachment: &RawAttachment,
    identities: &std::collections::HashMap<String, String>,
) {
    let mut lines: Vec<String> = Vec::new();
    if let Some(title) = &attachment.title {
        let title = title.trim();
        if !title.is_empty() {
            lines.push(format!("**{}**", render_mrkdwn(title, identities)));
        }
    }
    for raw in [&attachment.fallback, &attachment.text]
        .into_iter()
        .flatten()
    {
        let rendered = render_mrkdwn(raw.trim(), identities);
        let rendered = rendered.trim();
        if !rendered.is_empty() && !lines.iter().any(|l| l == rendered) {
            lines.push(rendered.to_owned());
        }
    }
    if !lines.is_empty() {
        sections.push(lines.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: &str, name: Option<&str>, im: bool) -> RawChannel {
        RawChannel {
            id: id.into(),
            name: name.map(str::to_owned),
            is_archived: false,
            is_im: im,
            user: if im { Some("U77".into()) } else { None },
            channel_type: None,
            members: Vec::new(),
            num_members: None,
        }
    }

    fn channel_with(
        id: &str,
        name: Option<&str>,
        channel_type: Option<&str>,
        user: Option<&str>,
        members: Vec<String>,
    ) -> RawChannel {
        RawChannel {
            id: id.into(),
            name: name.map(str::to_owned),
            is_archived: false,
            is_im: channel_type == Some("im"),
            user: user.map(str::to_owned),
            channel_type: channel_type.map(str::to_owned),
            members,
            num_members: None,
        }
    }

    fn message(ts: &str, text: &str, user: Option<&str>) -> RawMessage {
        RawMessage {
            ts: ts.into(),
            text: text.into(),
            user: user.map(str::to_owned),
            ..Default::default()
        }
    }

    fn identities() -> std::collections::HashMap<String, String> {
        [
            ("U1".to_owned(), "Wael".to_owned()),
            ("U77".to_owned(), "Priya".to_owned()),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn maps_channel_message_with_identity() {
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng-platform"), false),
            &message("1712345678.012345", "shipping the fix now", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            false,
        );
        assert_eq!(item.kind, EventKind::Message);
        assert_eq!(item.actor, "Wael");
        assert_eq!(item.title, "shipping the fix now");
        assert!(!item.attention, "plain channel message");
        assert!(!item.source_unread, "backfill history is read");
        assert_eq!(
            item.url.as_deref(),
            Some("https://acme.slack.com/archives/C1/p1712345678012345")
        );
        assert!(item.body.is_markdown());
    }

    #[test]
    fn maps_mention_with_attention_and_thread_grouping() {
        let mut msg = message("1712345999.5", "<@U0> can you look at MR !482?", Some("U1"));
        msg.thread_ts = Some("1712345678.012345".into());
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.kind, EventKind::Mention);
        assert!(item.attention);
        assert!(item.source_unread, "new arrivals are unread");
        assert_eq!(item.thread_id.as_deref(), Some("C1:1712345678.012345"));
    }

    #[test]
    fn maps_label_form_mention_with_attention() {
        // `<@U0|label>` must classify as a mention even though the bare
        // `<@U0>` token never appears.
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &message("1712345999.5", "<@U0|wael> can you look?", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.kind, EventKind::Mention);
        assert!(item.attention);
    }

    #[test]
    fn rich_text_user_channel_emoji_render_and_mention() {
        // Real `rich_text_section` payload: user/channel/emoji elements
        // carry user_id/channel_id/name, not text.
        let raw: RawMessage = serde_json::from_value(serde_json::json!({
            "ts": "1712345999.5",
            "text": "",
            "user": "U1",
            "blocks": [{
                "type": "rich_text",
                "block_id": "b1",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [
                        {"type": "user", "user_id": "U0"},
                        {"type": "text", "text": " please review "},
                        {"type": "channel", "channel_id": "C1"},
                        {"type": "text", "text": " "},
                        {"type": "emoji", "name": "eyes"}
                    ]
                }]
            }]
        }))
        .expect("rich_text payload parses");
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &raw,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        let body = item.body.as_str();
        assert!(body.contains("@U0"), "rendered mention: {body}");
        assert!(body.contains("#C1"), "rendered channel: {body}");
        assert!(body.contains(":eyes:"), "rendered emoji: {body}");
        assert_eq!(item.kind, EventKind::Mention, "block-only own mention");
        assert!(item.attention);
        assert!(
            item.title.contains("@U0"),
            "title includes rendered mention: {:?}",
            item.title
        );
    }

    #[test]
    fn maps_dm_with_attention_always() {
        let item = map_message(
            "slack-acme",
            &channel("D9", None, true),
            &message("1712345800.0", "vendor quote attached", Some("U77")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(item.attention, "DMs always need you");
        assert!(item.source_unread);
        assert!(item.title.starts_with("DM · Priya") || item.title.starts_with("vendor"));
        // where the title is the first line, the DM label surfaces in actor.
    }

    #[test]
    fn ts_parsing() {
        let dt = ts_to_datetime("1712345678.012345").unwrap();
        assert_eq!(dt.timestamp(), 1_712_345_678);
        assert_eq!(ts_to_f64("1712345678.012345"), Some(1_712_345_678.012_345));
        assert!(ts_to_datetime("junk").is_none());
    }

    #[test]
    fn member_display_prefers_display_name() {
        let member = RawMember {
            id: "U1".into(),
            deleted: false,
            is_bot: false,
            profile: RawProfile {
                display_name: "wael".into(),
                real_name: "Wael Rabah".into(),
            },
        };
        assert_eq!(member.display(), "wael");
    }

    // --- mrkdwn rendering -------------------------------------------------

    #[test]
    fn mrkdwn_user_mentions() {
        let ids = identities();
        assert_eq!(render_mrkdwn("<@U1> hi", &ids), "@Wael hi");
        assert_eq!(render_mrkdwn("<@U999> hi", &ids), "@U999 hi");
        assert_eq!(render_mrkdwn("<@U1|wael> hi", &ids), "@Wael hi");
        // Unknown user WITH a label: the label wins over the bare id.
        assert_eq!(render_mrkdwn("<@U999|wael> hi", &ids), "@wael hi");
        // Unknown user, empty label: id (pipe dropped).
        assert_eq!(render_mrkdwn("<@U999|> hi", &ids), "@U999 hi");
    }

    #[test]
    fn mrkdwn_channel_links() {
        let ids = identities();
        assert_eq!(render_mrkdwn("see <#C1|general>", &ids), "see #general");
        assert_eq!(render_mrkdwn("see <#C1>", &ids), "see #C1");
        // Empty label: id, trailing pipe dropped.
        assert_eq!(render_mrkdwn("see <#C1|>", &ids), "see #C1");
    }

    #[test]
    fn mrkdwn_urls() {
        let ids = identities();
        assert_eq!(
            render_mrkdwn("<https://example.com|Example>", &ids),
            "[Example](https://example.com)"
        );
        assert_eq!(
            render_mrkdwn("<https://example.com>", &ids),
            "https://example.com"
        );
    }

    #[test]
    fn mrkdwn_broadcasts_subteams_and_dates() {
        let ids = identities();
        assert_eq!(render_mrkdwn("<!channel>", &ids), "@channel");
        assert_eq!(render_mrkdwn("<!here>", &ids), "@here");
        assert_eq!(render_mrkdwn("<!subteam^S123|@eng>", &ids), "@eng");
        assert_eq!(
            render_mrkdwn(
                "<!date^1712345678^Posted {date} at {time}|Feb 3, 2026>",
                &ids
            ),
            "Feb 3, 2026"
        );
    }

    #[test]
    fn mrkdwn_mailto_and_date_without_fallback() {
        let ids = identities();
        assert_eq!(
            render_mrkdwn("<mailto:wael@example.com|Wael>", &ids),
            "[Wael](mailto:wael@example.com)"
        );
        assert_eq!(
            render_mrkdwn("<mailto:wael@example.com>", &ids),
            "wael@example.com"
        );
        // No fallback: the date itself, not the raw token.
        assert_eq!(
            render_mrkdwn("<!date^1712345678^Posted {date}>", &ids),
            "2024-04-05"
        );
    }

    #[test]
    fn mrkdwn_combined_and_passthrough() {
        let ids = identities();
        assert_eq!(
            render_mrkdwn("<@U1> posted in <#C1|eng> — <https://x.com|link>", &ids),
            "@Wael posted in #eng — [link](https://x.com)"
        );
        assert_eq!(
            render_mrkdwn("plain text, no tokens", &ids),
            "plain text, no tokens"
        );
        assert_eq!(render_mrkdwn("a < b and c > d", &ids), "a < b and c > d");
        assert_eq!(render_mrkdwn("unclosed <@U1", &ids), "unclosed <@U1");
    }

    // --- conversation fields ----------------------------------------------

    #[test]
    fn channel_message_carries_conversation_fields() {
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng-platform"), false),
            &message("1712345678.012345", "shipping the fix now", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            false,
        );
        assert_eq!(item.conversation_id.as_deref(), Some("C1"));
        assert_eq!(item.context_label.as_deref(), Some("#eng-platform"));
    }

    #[test]
    fn dm_label_is_other_users_display_name() {
        let item = map_message(
            "slack-acme",
            &channel("D9", None, true),
            &message("1712345800.0", "vendor quote attached", Some("U77")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.conversation_id.as_deref(), Some("D9"));
        assert_eq!(item.context_label.as_deref(), Some("Priya"));
    }

    #[test]
    fn dm_label_falls_back_to_user_id_then_dm() {
        // Unknown counterpart: user id.
        let mut ch = channel("D9", None, true);
        ch.user = Some("U999".into());
        let item = map_message(
            "slack-acme",
            &ch,
            &message("1712345800.0", "hi", Some("U999")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("U999"));
        // No counterpart at all (own message in an unknown DM): "dm".
        let mut ch2 = channel("D9", None, false);
        ch2.channel_type = Some("im".into());
        ch2.user = None;
        let item = map_message(
            "slack-acme",
            &ch2,
            &message("1712345800.0", "hi", Some("U0")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("dm"));

        // Socket cache-miss DM from the peer: `synthesize_channel` fills
        // `user` from the author, so the label names the peer, not "dm".
        let mut ch3 = channel("D9", None, false);
        ch3.channel_type = Some("im".into());
        ch3.user = Some("U77".into());
        let item = map_message(
            "slack-acme",
            &ch3,
            &message("1712345800.0", "hi", Some("U77")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("Priya"));
        assert!(item.attention, "DM-like attention survives synthesis");
    }

    #[test]
    fn mpim_label_joins_member_names() {
        let ch = channel_with(
            "G1",
            None,
            Some("mpim"),
            None,
            vec!["U1".into(), "U77".into()],
        );
        let item = map_message(
            "slack-acme",
            &ch,
            &message("1712345800.0", "standup notes", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.conversation_id.as_deref(), Some("G1"));
        assert_eq!(item.context_label.as_deref(), Some("Wael, Priya"));
        assert!(item.attention, "mpim counts as DM-like");
    }

    #[test]
    fn mpim_label_falls_back_to_name_then_id() {
        let named = channel_with("G1", Some("trio"), Some("mpim"), None, vec![]);
        let item = map_message(
            "slack-acme",
            &named,
            &message("1712345800.0", "hi", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("#trio"));

        let unnamed = channel_with("G1", None, Some("mpim"), None, vec![]);
        let item = map_message(
            "slack-acme",
            &unnamed,
            &message("1712345800.0", "hi", Some("U1")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("G1"));
    }

    #[test]
    fn socket_message_channel_type_threads_through() {
        // Channel synthesized from a socket event (cache miss): only the
        // message's channel_type is known. mpim must still be DM-like.
        let mut msg = message("1712345800.0", "planning doc shared", Some("U77"));
        msg.channel_type = Some("mpim".into());
        let ch = channel_with("G9", None, Some("mpim"), None, vec![]);
        let item = map_message(
            "slack-acme",
            &ch,
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(item.attention, "socket mpim is DM-like");
        assert_eq!(item.context_label.as_deref(), Some("G9"));

        // And a socket `im` with a cached channel carrying the user.
        let mut msg2 = message("1712345800.0", "hi", Some("U77"));
        msg2.channel_type = Some("im".into());
        let cached = channel("D9", None, true);
        let item = map_message(
            "slack-acme",
            &cached,
            &msg2,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.context_label.as_deref(), Some("Priya"));
        assert!(item.attention);
    }

    // --- body assembly -----------------------------------------------------

    #[test]
    fn body_assembles_files_reactions_edited_and_attachments() {
        let mut msg = message("1712345678.012345", "<@U1> see attached", Some("U77"));
        msg.files = vec![
            RawFile {
                name: Some("q3-report.pdf".into()),
                title: Some("Q3 Report".into()),
                url_private: Some("https://files.slack.com/q3".into()),
                mimetype: Some("application/pdf".into()),
                filetype: Some("pdf".into()),
            },
            RawFile {
                name: Some("notes.txt".into()),
                title: None,
                url_private: None,
                mimetype: None,
                filetype: None,
            },
        ];
        msg.attachments = vec![RawAttachment {
            fallback: Some("Deploy failed".into()),
            text: Some("CI job <https://ci.example.com/482|#482> failed".into()),
            title: Some("Build".into()),
        }];
        msg.reactions = vec![
            RawReaction {
                name: "white_check_mark".into(),
                count: 3,
                users: vec!["U1".into(), "U77".into()],
            },
            RawReaction {
                name: "eyes".into(),
                count: 1,
                users: vec!["U0".into()],
            },
        ];
        msg.edited = Some(RawEdited {
            ts: Some("1712345900.0".into()),
            user: Some("U77".into()),
        });
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        let body = item.body.as_str();
        assert!(body.contains("@Wael see attached"), "body: {body}");
        assert!(
            body.contains("📎 Q3 Report — https://files.slack.com/q3"),
            "body: {body}"
        );
        assert!(
            body.contains("📎 notes.txt"),
            "title falls back to name: {body}"
        );
        assert!(body.contains("**Build**"), "attachment title: {body}");
        assert!(
            body.contains("Deploy failed"),
            "attachment fallback: {body}"
        );
        assert!(
            body.contains("CI job [#482](https://ci.example.com/482) failed"),
            "attachment text rendered: {body}"
        );
        assert!(body.contains(":white_check_mark: ×3"), "reactions: {body}");
        assert!(body.contains(":eyes: ×1"), "reactions: {body}");
        assert!(body.contains("(edited)"), "edited marker: {body}");
        assert!(item.body.is_markdown());
    }

    #[test]
    fn body_renders_blocks_when_text_empty() {
        let mut msg = message("1712345678.012345", "", Some("U1"));
        msg.blocks = vec![
            RawBlock {
                block_type: "header".into(),
                text: Some(RawTextObject {
                    object_type: "plain_text".into(),
                    text: "Deploy green".into(),
                }),
                ..Default::default()
            },
            RawBlock {
                block_type: "rich_text".into(),
                elements: vec![RawBlockElement {
                    element_type: "rich_text_section".into(),
                    text: Some(serde_json::json!({
                        "type": "text", "text": "all checks passed"
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            false,
        );
        let body = item.body.as_str();
        assert!(body.contains("Deploy green"), "body: {body}");
        assert!(body.contains("all checks passed"), "body: {body}");
        assert_eq!(item.title, "Deploy green");
    }

    #[test]
    fn subtype_titles_and_bodies_are_never_empty() {
        let ch = channel("C1", Some("eng"), false);
        let ids = identities();
        for (subtype, needle) in [
            ("channel_join", "joined"),
            ("channel_leave", "left"),
            ("channel_name", "renamed"),
            ("channel_topic", "topic"),
            ("channel_purpose", "purpose"),
            ("channel_archive", "archived"),
            ("file_share", "file"),
            ("pinned_item", "pinned"),
            ("message_deleted", "deleted"),
            ("bot_message", "bot"),
            // Private-channel twins of the channel_* subtypes.
            ("group_join", "joined"),
            ("group_leave", "left"),
            ("group_name", "renamed"),
            ("group_topic", "topic"),
            ("group_purpose", "purpose"),
            ("group_archive", "archived"),
        ] {
            let mut msg = message("1712345678.012345", "", Some("U1"));
            msg.subtype = Some(subtype.into());
            if subtype == "pinned_item" {
                msg.pinned_to = Some("1712345000.0".into());
            }
            let item = map_message(
                "slack-acme",
                &ch,
                &msg,
                &ids,
                "U0",
                "https://acme.slack.com",
                true,
            );
            assert!(!item.title.is_empty(), "{subtype} title empty");
            assert!(!item.body.as_str().is_empty(), "{subtype} body empty");
            assert!(
                item.title.to_lowercase().contains(needle)
                    || item.body.as_str().to_lowercase().contains(needle),
                "{subtype}: expected {needle:?} in title/body, got title={:?} body={:?}",
                item.title,
                item.body.as_str()
            );
        }
    }

    #[test]
    fn file_share_lists_its_files() {
        let mut msg = message("1712345678.012345", "", Some("U1"));
        msg.subtype = Some("file_share".into());
        msg.files = vec![RawFile {
            name: Some("deck.pptx".into()),
            title: Some("Launch deck".into()),
            url_private: Some("https://files.slack.com/deck".into()),
            mimetype: None,
            filetype: None,
        }];
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(
            item.body
                .as_str()
                .contains("📎 Launch deck — https://files.slack.com/deck"),
            "body: {}",
            item.body.as_str()
        );
        assert!(!item.title.is_empty());
    }

    #[test]
    fn old_payloads_still_parse_and_map() {
        // Pre-S1b payloads: none of the new fields present.
        let raw: RawMessage = serde_json::from_value(serde_json::json!({
            "ts": "1712345678.012345",
            "text": "<@U1> ping",
            "user": "U77"
        }))
        .expect("legacy payload parses");
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &raw,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert_eq!(item.title, "@Wael ping");
        assert_eq!(item.conversation_id.as_deref(), Some("C1"));
        assert_eq!(item.context_label.as_deref(), Some("#eng"));

        // Full-fidelity payload with every new field.
        let raw: RawMessage = serde_json::from_value(serde_json::json!({
            "ts": "1712345678.012345",
            "text": "hi",
            "user": "U1",
            "files": [{"name": "a.txt", "title": "A", "url_private": "https://f/a", "mimetype": "text/plain", "filetype": "txt"}],
            "attachments": [{"fallback": "fb", "text": "body", "title": "T"}],
            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "hello <@U77>"}}],
            "reactions": [{"name": "eyes", "count": 1, "users": ["U0"]}],
            "edited": {"ts": "1712345900.0", "user": "U1"}
        }))
        .expect("full payload parses");
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &raw,
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        let body = item.body.as_str();
        assert!(body.contains("📎 A — https://f/a"), "body: {body}");
        assert!(body.contains("**T**"), "body: {body}");
        assert!(body.contains("fb"), "body: {body}");
        assert!(body.contains("hello @Priya"), "block text rendered: {body}");
        assert!(body.contains(":eyes: ×1"), "body: {body}");
        assert!(body.contains("(edited)"), "body: {body}");
    }

    // --- self-message read parity + thread-root semantics ------------------

    #[test]
    fn self_messages_are_read_and_not_attention() {
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &message("1712345678.012345", "my own note", Some("U0")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(!item.source_unread, "our own message is read by definition");
        assert!(!item.attention);

        // Even a self-mention: still read, no attention.
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &message("1712345678.012345", "<@U0> note to self", Some("U0")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(!item.source_unread);
        assert!(!item.attention);

        // And in a DM we wrote: dm_like must not resurrect attention.
        let item = map_message(
            "slack-acme",
            &channel("D9", None, true),
            &message("1712345800.0", "sent from my phone", Some("U0")),
            &identities(),
            "U0",
            "https://acme.slack.com",
            true,
        );
        assert!(!item.source_unread);
        assert!(!item.attention);
    }

    #[test]
    fn thread_root_without_thread_ts_keeps_native_id_semantics() {
        // reply_count > 0 but no thread_ts: standalone item (thread_id
        // None) whose native_id (channel:ts) is the downstream thread
        // key (store falls back to native_id when thread_id is NULL).
        let mut msg = message("1712345678.012345", "parent with replies", Some("U1"));
        msg.reply_count = 3;
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &msg,
            &identities(),
            "U0",
            "https://acme.slack.com",
            false,
        );
        assert_eq!(item.thread_id, None);
        assert_eq!(item.key.native_id, "C1:1712345678.012345");

        // The reply itself carries thread_ts = parent ts and groups.
        let mut reply = message("1712345700.0", "reply", Some("U77"));
        reply.thread_ts = Some("1712345678.012345".into());
        let item = map_message(
            "slack-acme",
            &channel("C1", Some("eng"), false),
            &reply,
            &identities(),
            "U0",
            "https://acme.slack.com",
            false,
        );
        assert_eq!(item.thread_id.as_deref(), Some("C1:1712345678.012345"));
        assert_eq!(item.key.native_id, "C1:1712345700.0");
    }
}
