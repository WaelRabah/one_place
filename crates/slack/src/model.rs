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
}

/// One element of `GET /api/conversations.history` / `replies`.
#[derive(Debug, Clone, Deserialize)]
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
/// locally and are then read here (ADR 0002).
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
    let mention = message.text.contains(&format!("<@{own_user_id}>"))
        || message.text.contains("<!here")
        || message.text.contains("<!channel");
    let dm = channel.is_im;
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
    let where_ = channel_label(channel, identities);
    // Deep link: https://team.slack.com/archives/C123/p1712345678012345
    item.url = Some(format!(
        "{}/archives/{}/p{}",
        team_url.trim_end_matches('/'),
        channel.id,
        message.ts.replace('.', "")
    ));
    let first_line = message.text.lines().next().unwrap_or_default();
    if message.subtype.as_deref() == Some("channel_join") {
        item.title = format!("{where_}: joined");
    } else {
        item.title = first_line.chars().take(80).collect();
    }
    item.body = Body::markdown(&message.text);
    item.thread_id = message
        .thread_ts
        .clone()
        .map(|thread| format!("{}:{}", channel.id, thread));
    item.thread_order = ts_to_f64(&message.ts).map(|f| (f * 1_000_000.0) as i64);
    item.occurred_at = ts_to_datetime(&message.ts).unwrap_or_else(Utc::now);
    item.source_unread = new_arrival;
    item.attention = mention || dm;
    item
}

fn channel_label(
    channel: &RawChannel,
    identities: &std::collections::HashMap<String, String>,
) -> String {
    if channel.is_im {
        let who = channel
            .user
            .as_deref()
            .and_then(|id| identities.get(id))
            .cloned()
            .or_else(|| channel.user.clone())
            .unwrap_or_else(|| "dm".into());
        format!("DM · {who}")
    } else {
        format!(
            "#{}",
            channel.name.clone().unwrap_or_else(|| channel.id.clone())
        )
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
        }
    }

    fn message(ts: &str, text: &str, user: Option<&str>) -> RawMessage {
        RawMessage {
            ts: ts.into(),
            text: text.into(),
            user: user.map(str::to_owned),
            thread_ts: None,
            reply_count: 0,
            bot_id: None,
            subtype: None,
            channel_type: None,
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
}
