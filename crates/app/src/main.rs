//! One Place — the composition root.
//!
//! This crate is the only place that knows about both the UI (Iced) and
//! every plugin crate: it builds the store, ingestor, AppService and
//! supervisor, registers the plugins, and wires host [`HostEvent`]s into
//! the Elm loop. Core and plugins never depend on Iced (ADR 0000).
//!
//! First run seeds `~/.config/one-place/config.toml` with a single demo
//! `mock` source so the app opens with the full experience; real sources
//! (GitHub, GitLab, Slack, Outlook) are added to that same file as those
//! plugins land, and can be swapped without touching this crate.

mod theme;

use std::collections::BTreeMap;
use std::sync::Arc;

use iced::futures::SinkExt;
use iced::keyboard::key::{Key, Named};
use iced::widget::{
    button, column, container, markdown, row, rule, scrollable, space, stack, text, text_input,
};
use iced::{Alignment, Color, Element, Font, Length, Padding, Subscription, Task, Theme};

use one_place_core::app_service::{AppService, HostEvent};
use one_place_core::config::{Config, SourceConfig};
use one_place_core::store::{ConversationSummary, Counts, ItemRow, Keyset, PageQuery, Store};
use one_place_core::supervisor::Supervisor;
use one_place_sdk::{AuthAnswer, AuthPrompt, EventKind, SyncState};

use theme::Tokens;

/// Rail drawer width. The rail is an overlay drawer now, not a layout
/// column — the inbox and the reader always span the full window width.
const DRAWER_WIDTH: f32 = 190.0;
const PAGE_SIZE: u32 = 100;

const PALETTE_INPUT_ID: &str = "palette-input";
const AUTH_INPUT_ID: &str = "auth-input";
const SEARCH_INPUT_ID: &str = "search-input";
const SETTINGS_INSTANCE_INPUT_ID: &str = "settings-instance-input";

/// Plugins the Add-source form can create (registry ids).
const KNOWN_PLUGINS: &[&str] = &["github", "gitlab", "slack", "graph-mail", "mock"];

fn main() -> iced::Result {
    iced::application(boot, update, view)
        .title("One Place")
        .theme(current_theme)
        .subscription(subscription)
        .window_size(iced::Size::new(1180.0, 760.0))
        .run()
}

// ---------------------------------------------------------------------------
// Host wiring
// ---------------------------------------------------------------------------

fn load_or_seed_config() -> Config {
    let path = Config::default_path().ok();
    let exists = path.as_ref().is_some_and(|p| p.exists());
    let mut config = Config::load_default().unwrap_or_default();
    if !exists && config.sources.is_empty() {
        // First run: a demo source so the app is alive immediately.
        // Swap it in config.toml when real plugins are configured.
        config.sources.insert(
            "demo".to_owned(),
            SourceConfig {
                plugin: "mock".to_owned(),
                enabled: true,
                options: toml::Table::new(),
            },
        );
        if let Some(path) = path {
            if let Err(e) = config.save_to(&path) {
                tracing::warn!(error = %e, "could not seed default config");
            }
        }
    }
    config
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Message {
    Key {
        key: Key,
        command: bool,
    },
    Host(HostEvent),
    SelectSource(Option<String>),
    SelectConversation(Option<String>),
    LoadMore,
    ToggleKindFilter(EventKind),
    SelectFolder(Option<String>),
    SelectItem(usize),
    MarkAllRead,
    Refresh,
    ToggleUnreadOnly,
    OpenUrl(String),
    DismissSelected,
    OpenInSource,
    ToggleSidebar,
    ToggleDetail,
    ToggleTheme,
    ToggleReducedMotion,
    TogglePalette,
    PaletteInput(String),
    PaletteExecute,
    // Settings (step 16).
    ToggleSettings,
    /// Open Settings (never toggle-close) and focus the add-source form.
    OpenSettingsAddSource,
    SettingsToggleSource(String),
    SettingsRemoveSource(String),
    SettingsPickPlugin(String),
    SettingsInstanceInput(String),
    SettingsOptionsInput(String),
    SettingsAddSource,
    SettingsApplied,
    // The auth modal answering plugin login prompts (step 16).
    AuthInput(String),
    AuthSubmit,
    AuthDismiss,
    // Full-text search (step 17).
    ToggleSearch,
    SearchInput(String),
    ClearSearch,
}

/// One selectable command in the ⌘K palette.
#[derive(Debug, Clone)]
struct Command {
    label: String,
    action: CommandAction,
}

#[derive(Debug, Clone)]
enum CommandAction {
    SelectSource(Option<String>),
    SelectConversation(Option<String>),
    ToggleKindFilter(EventKind),
    Refresh,
    MarkAllRead,
    ToggleTheme,
    ToggleMotion,
    ToggleSettings,
    OpenSettingsAddSource,
    ToggleSearch,
    ToggleSidebar,
    ToggleDetail,
    ToggleUnreadOnly,
    DismissSelected,
    OpenInSource,
    ToggleSourceEnabled(String),
}

/// One pending plugin login flow, shown as a modal.
struct PendingAuth {
    instance: String,
    prompt: AuthPrompt,
    /// Paste-secret input buffer.
    input: String,
}

/// The Add-source form in settings.
#[derive(Debug, Clone, Default)]
struct AddSourceForm {
    /// Selected plugin id (empty until a chip is picked).
    plugin: String,
    instance: String,
    /// `key=value` pairs, comma separated.
    options: String,
}

struct App {
    // Host handles; cloned into tasks.
    app: Arc<AppService>,
    supervisor: Arc<Supervisor>,
    config: Config,

    // View data, always re-queried from the read model.
    rows: Vec<ItemRow>,
    counts: Counts,
    health: Vec<(String, String, SyncState)>,
    /// Conversation roll-ups for the active source (rail "Channels"
    /// section). Empty for providers that set no conversation identity
    /// (mock etc.) — the section then simply does not render.
    conversations: Vec<ConversationSummary>,
    detail: Option<Vec<ItemRow>>,
    /// Keyset cursor for the NEXT inbox page: `Some` only past the
    /// first page, built from the last loaded row by [`keyset_of`].
    /// Reset by every [`App::reload`]; `LoadMore` advances it.
    next_before: Option<Keyset>,
    /// True once a page came back short (< PAGE_SIZE): the inbox is
    /// fully loaded and the "Load more" button hides.
    exhausted: bool,

    /// Full-text search mode (FTS5 across title + body).
    searching: bool,
    search_input: String,
    search_count: u64,

    source: Option<String>,
    /// Active conversation filter (`conversation_id = ?` on the page
    /// query); `None` = all conversations of the active source.
    conversation: Option<String>,
    kind_filter: Option<EventKind>,
    /// Provider folder scope (mail navigation); `None` spans all folders.
    folder_filter: Option<String>,
    unread_only: bool,
    selected: usize,
    detail_open: bool,
    /// Parsed markdown of the detail root, rebuilt with `reload_detail`.
    detail_md: Vec<markdown::Item>,
    /// Parsed markdown of EVERY detail thread row, aligned by index
    /// with `detail` (`detail_mds[0]` is the root's parse — kept in
    /// sync with `detail_md`; replies render from here).
    detail_mds: Vec<Vec<markdown::Item>>,

    dark: bool,
    reduced_motion: bool,
    /// Left-rail visibility; everything in the rail is also in Cmd+K.
    sidebar_open: bool,

    palette_open: bool,
    palette_input: String,
    palette_selected: usize,

    /// Settings route (step 16).
    settings_open: bool,
    settings_form: AddSourceForm,

    /// A plugin login prompt awaiting the user's answer.
    pending_auth: Option<PendingAuth>,

    /// Last query error surfaced in the status bar, if any.
    error: Option<String>,
}

impl App {
    fn new() -> Self {
        let store = match Store::open(None) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                eprintln!("fatal: could not open the One Place database: {e}");
                std::process::exit(1);
            }
        };
        let (app, ingestor) = AppService::with_ingestor(store);
        let app = Arc::new(app);
        let supervisor = Supervisor::new(
            Arc::clone(app.store()),
            Arc::clone(&app),
            Arc::new(ingestor),
        )
        // Production posture: tokens live in the OS keychain (service
        // "one-place", account "<instance>:<key>") — never in
        // config.toml or the database.
        .with_keychain();
        supervisor.register("mock", Arc::new(|| Arc::new(one_place_mock::MockPlugin)));
        supervisor.register(
            "github",
            Arc::new(|| Arc::new(one_place_github::GithubPlugin)),
        );
        supervisor.register(
            "gitlab",
            Arc::new(|| Arc::new(one_place_gitlab::GitlabPlugin)),
        );
        supervisor.register(
            "slack",
            Arc::new(|| Arc::new(one_place_slack::SlackPlugin::new())),
        );
        supervisor.register(
            "graph-mail",
            Arc::new(|| {
                Arc::new(one_place_graph_mail::GraphMailPlugin)
                    as Arc<dyn one_place_sdk::SourcePlugin>
            }),
        );
        let supervisor = Arc::new(supervisor);

        let config = load_or_seed_config();
        let dark = config.ui.theme.as_deref() == Some("dark");
        let reduced_motion = config.ui.reduced_motion.unwrap_or(false);
        let sidebar_open = config.ui.sidebar_open.unwrap_or(true);

        let mut app_ui = Self {
            app,
            supervisor,
            config,
            rows: Vec::new(),
            counts: Counts::default(),
            health: Vec::new(),
            conversations: Vec::new(),
            detail: None,
            next_before: None,
            exhausted: false,
            searching: false,
            search_input: String::new(),
            search_count: 0,
            source: None,
            conversation: None,
            kind_filter: None,
            folder_filter: None,
            unread_only: false,
            selected: 0,
            detail_open: false,
            detail_md: Vec::new(),
            detail_mds: Vec::new(),
            dark,
            reduced_motion,
            sidebar_open,
            palette_open: false,
            palette_input: String::new(),
            palette_selected: 0,
            settings_open: false,
            settings_form: AddSourceForm::default(),
            pending_auth: None,
            error: None,
        };
        app_ui.reload();
        app_ui
    }

    /// The first-page query for the current filters. Load-more pages
    /// pass `before: self.next_before` instead (see `load_more`).
    fn page_query(&self) -> PageQuery {
        PageQuery {
            instance: self.source.clone(),
            enabled_instances: self.enabled_instance_filter(),
            kind: self.kind_filter,
            folder: self.folder_filter.clone(),
            conversation_id: self.conversation.clone(),
            ascending: false,
            unread_only: self.unread_only,
            attention_only: false,
            include_dismissed: false,
            before: None,
            limit: PAGE_SIZE,
        }
    }

    /// Instances currently enabled in config. Disabled sources keep
    /// their stored history but vanish from views and navigation.
    fn enabled_instance_names(&self) -> Vec<String> {
        self.config
            .sources
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The enabled-instance allowlist handed to the store. Always
    /// `Some`: the app means the filter, so `Some(vec![])` (every
    /// source disabled, or none configured) correctly shows nothing
    /// instead of the store's unfiltered `None` default. Composition
    /// with an explicit source selection differs by query: `page` /
    /// `counts` bypass the allowlist when an instance is named,
    /// while `conversations` composes — a disabled source's channels
    /// must never appear in the rail even when it is the active
    /// source.
    fn enabled_instance_filter(&self) -> Option<Vec<String>> {
        Some(self.enabled_instance_names())
    }

    /// Persist ui preferences (theme, motion) into the config file so
    /// they survive restarts. Best effort: a read-only config path just
    /// logs.
    fn persist_ui_prefs(&mut self) {
        let mut config = self.config.clone();
        config.ui.theme = Some(if self.dark {
            "dark".into()
        } else {
            "light".into()
        });
        config.ui.reduced_motion = Some(self.reduced_motion);
        config.ui.sidebar_open = Some(self.sidebar_open);
        match one_place_core::config::Config::default_path() {
            Ok(path) => {
                if let Err(e) = config.save_to(&path) {
                    tracing::warn!(error = %e, "could not save ui prefs");
                } else {
                    self.config = config;
                }
            }
            Err(e) => tracing::warn!(error = %e, "no config path"),
        }
    }

    /// Re-query everything the UI shows. Cheap, indexed, and the single
    /// source of truth for view state.
    fn reload(&mut self) {
        // Every reload goes back to the first page: paging resets and
        // the keyset cursor is recomputed from the fresh page below.
        self.next_before = None;
        self.exhausted = false;
        if self.searching && !self.search_input.trim().is_empty() {
            // The store filters disabled instances in SQL, before the
            // limit — no post-filtering that could starve results.
            match self.app.search(
                self.search_input.trim(),
                &self.enabled_instance_filter(),
                200,
            ) {
                Ok(rows) => {
                    if self.selected >= rows.len() {
                        self.selected = rows.len().saturating_sub(1);
                    }
                    self.search_count = rows.len() as u64;
                    self.rows = rows;
                    self.error = None;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
            // Search results are not keyset-paged; never offer Load more
            // over them (the view also gates on `!searching`).
            self.exhausted = true;
        } else {
            match self.app.page(&self.page_query()) {
                Ok(rows) => {
                    self.exhausted = (rows.len() as u32) < PAGE_SIZE;
                    self.next_before = rows.last().map(keyset_of);
                    if self.selected >= rows.len() {
                        self.selected = rows.len().saturating_sub(1);
                    }
                    self.rows = rows;
                    self.error = None;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        if let Ok(counts) = self
            .app
            .counts(self.source.as_deref(), &self.enabled_instance_filter())
        {
            self.counts = counts;
        }
        if let Ok(health) = self.app.source_health() {
            self.health = health;
        }
        // Rail "Channels": roll-ups for the ACTIVE source (None = all
        // enabled sources). The enabled allowlist composes with the
        // source selection in the store, so a disabled source's
        // conversations never leak into the unified rail (selecting
        // one would open an empty inbox). Providers without
        // conversation identity keep this empty, so the section never
        // renders for them.
        self.conversations = self
            .app
            .conversations(self.source.as_deref(), &self.enabled_instance_filter())
            .unwrap_or_default();
        self.reload_detail();
        self.sync_config_toggle_state();
    }

    /// Fetch the next keyset page and append it (deduped by
    /// `(instance, native_id)`) without disturbing the selection or
    /// the open detail — the user keeps reading where they were.
    fn load_more(&mut self) {
        if self.exhausted || self.searching {
            return;
        }
        let Some(last) = self.rows.last().cloned() else {
            self.exhausted = true;
            return;
        };
        // Advance the cursor from the tail we actually hold; the store
        // returns rows strictly after it in inbox order.
        let before = keyset_of(&last);
        self.next_before = Some(before.clone());
        let mut query = self.page_query();
        query.before = Some(before);
        match self.app.page(&query) {
            Ok(mut page) => {
                if (page.len() as u32) < PAGE_SIZE {
                    self.exhausted = true;
                }
                let mut known: std::collections::HashSet<(String, String)> = self
                    .rows
                    .iter()
                    .map(|r| (r.instance.clone(), r.native_id.clone()))
                    .collect();
                let before_len = self.rows.len();
                for row in page.drain(..) {
                    let key = (row.instance.clone(), row.native_id.clone());
                    if known.insert(key) {
                        self.rows.push(row);
                    }
                }
                // Dedupe can only shrink the page; if nothing survived
                // and the store still says there is more, keep going
                // from the new tail rather than offering a dead button.
                if self.rows.len() == before_len && !self.exhausted {
                    if let Some(tail) = self.rows.last() {
                        let cursor = keyset_of(tail);
                        if Some(&cursor) != self.next_before.as_ref() {
                            self.next_before = Some(cursor);
                        } else {
                            self.exhausted = true;
                        }
                    } else {
                        self.exhausted = true;
                    }
                } else if let Some(tail) = self.rows.last() {
                    self.next_before = Some(keyset_of(tail));
                }
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn reload_detail(&mut self) {
        if !self.detail_open {
            self.detail = None;
            self.detail_md = Vec::new();
            self.detail_mds = Vec::new();
            return;
        }
        self.detail = self.selected_row().and_then(|row| {
            self.app
                .thread_for(&row.instance, &row.native_id)
                .ok()
                .filter(|thread| !thread.is_empty())
        });
        // Parse EVERY thread row (root + replies), aligned by index
        // with `detail`; replies render from `detail_mds` as markdown.
        self.detail_mds = match &self.detail {
            Some(thread) => thread
                .iter()
                .map(|row| markdown::parse(&row.body_md).collect())
                .collect(),
            None => Vec::new(),
        };
        self.detail_md = self.detail_mds.first().cloned().unwrap_or_default();
        // Fallback: when the thread reload came up empty (error or
        // missing row), `reader_view` still renders the selected row —
        // parse THAT row's body into `detail_md` here (the pane borrows
        // UI state, so the parse cannot live in the view) instead of
        // leaving the cleared empty parse, which rendered a blank card.
        if self.detail.is_none() {
            if let Some(row) = self.selected_row() {
                let body_md = row.body_md.clone();
                self.detail_md = markdown::parse(&body_md).collect();
            }
        }
    }

    fn selected_row(&self) -> Option<&ItemRow> {
        self.rows.get(self.selected)
    }

    /// Keep ui toggles consistent if the config was changed out-of-band.
    fn sync_config_toggle_state(&mut self) {}

    /// Persist the whole config (settings edits), then hand it to the
    /// supervisor: instances start/stop per the new state, no app
    /// restart, no data loss. Returns the task so `update` can chain.
    fn apply_config_changes(&mut self) -> Task<Message> {
        let config = self.config.clone();
        let path = match one_place_core::config::Config::default_path() {
            Ok(path) => path,
            Err(e) => {
                tracing::warn!(error = %e, "no config path");
                return Task::none();
            }
        };
        if let Err(e) = config.save_to(&path) {
            self.error = Some(format!("could not save config: {e}"));
            return Task::none();
        }
        self.config = config.clone();
        let supervisor = Arc::clone(&self.supervisor);
        Task::perform(
            async move {
                supervisor.apply_config(&config).await;
            },
            |_| Message::SettingsApplied,
        )
    }

    /// Drop an explicit source selection together with the folder scope
    /// tied to it, so disabling or removing the viewed source never
    /// leaves an invisible folder filter active in the unified view.
    fn clear_active_source(&mut self) {
        self.source = None;
        self.folder_filter = None;
        self.conversation = None;
        self.selected = 0;
    }

    /// Flip a source's enabled flag in config. Disabling the source
    /// currently being viewed clears the selection first (like
    /// removal): the store's explicit-instance bypass would otherwise
    /// keep its history on screen in the unified view.
    fn toggle_source_enabled(&mut self, instance: &str) {
        let Some(source) = self.config.sources.get_mut(instance) else {
            return;
        };
        source.enabled = !source.enabled;
        let disabled = !source.enabled;
        if disabled && self.source.as_deref() == Some(instance) {
            self.clear_active_source();
        }
    }

    /// Remove a source from config; removing the viewed source clears
    /// the selection and folder scope just like disabling it does.
    fn remove_source(&mut self, instance: &str) {
        self.config.sources.remove(instance);
        if self.source.as_deref() == Some(instance) {
            self.clear_active_source();
        }
    }

    /// The Add-source form, parsed. `Err` carries a user-facing reason.
    fn parse_add_source(&self) -> Result<(String, SourceConfig), String> {
        let form = &self.settings_form;
        if form.plugin.is_empty() {
            return Err("pick a plugin first".into());
        }
        let name = form.instance.trim();
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err("instance name must be letters, digits, `_` or `-`".into());
        }
        if self.config.sources.contains_key(name) {
            return Err(format!("an instance named {name:?} already exists"));
        }
        Ok((
            name.to_owned(),
            SourceConfig {
                plugin: form.plugin.clone(),
                enabled: true,
                options: parse_options_fields(&form.options)?,
            },
        ))
    }

    fn set_source(&mut self, source: Option<String>) {
        self.source = source;
        // Folder and conversation scopes are tied to the previous source:
        // switching source (rail or palette) must not leave an invisible
        // filter producing an empty view.
        self.folder_filter = None;
        self.conversation = None;
        self.selected = 0;
        self.reload();
    }

    /// Jump to one conversation of the active source (or back to all
    /// conversations with `None`): reset selection + paging, reload.
    fn set_conversation(&mut self, conversation: Option<String>) {
        self.conversation = conversation;
        // A conversation spans the active source; a mail folder scope
        // from before must not hide its items.
        self.folder_filter = None;
        self.selected = 0;
        self.reload();
    }

    fn move_selection(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        let next = (self.selected as i32 + delta).clamp(0, self.rows.len() as i32 - 1);
        self.selected = next as usize;
        self.reload_detail();
    }

    fn set_detail(&mut self, open: bool) {
        // The reader is a full-window takeover: it flips instantly in
        // both motion modes (no slide animation to gate on
        // `reduced_motion` anymore).
        if open && self.rows.is_empty() {
            return;
        }
        self.detail_open = open;
        if open {
            if let Some(row) = self.selected_row() {
                let key = one_place_sdk::item::ItemKey::new(&row.instance, &row.native_id);
                // Opening marks the WHOLE thread read atomically
                // (root + replies, socket parent included); single-item
                // mark_read is the fallback if that ever errors.
                if self.app.mark_thread_read(&key).is_err() {
                    let _ = self.app.mark_read(&key);
                }
                self.reload();
            }
        } else {
            self.detail = None;
        }
    }

    /// The rail list: "All sources" + one row per configured instance.
    fn rail_sources(&self) -> Vec<(String, u64, SyncState)> {
        let mut sources: Vec<(String, u64, SyncState)> = self
            .config
            .sources
            .iter()
            .map(|(instance, source)| {
                let unread = self.counts.per_instance.get(instance).copied().unwrap_or(0);
                let state = self
                    .health
                    .iter()
                    .find(|(i, _, _)| i == instance)
                    .map(|(_, _, s)| *s)
                    .unwrap_or(SyncState::Disabled);
                let _ = source;
                (instance.clone(), unread, state)
            })
            .collect();
        sources.sort_by(|a, b| a.0.cmp(&b.0));
        sources
    }

    fn kind_unread(&self, kind: &str) -> u64 {
        self.counts.per_kind.get(kind).copied().unwrap_or(0)
    }

    fn palette_commands(&self) -> Vec<Command> {
        let mut commands = vec![
            Command {
                label: "Refresh all sources".into(),
                action: CommandAction::Refresh,
            },
            Command {
                label: "Go to all sources".into(),
                action: CommandAction::SelectSource(None),
            },
            Command {
                label: "Go to all conversations".into(),
                action: CommandAction::SelectConversation(None),
            },
            Command {
                label: if self.sidebar_open {
                    "Hide sidebar".into()
                } else {
                    "Show sidebar".into()
                },
                action: CommandAction::ToggleSidebar,
            },
            Command {
                label: if self.detail_open {
                    "Close reader".into()
                } else {
                    "Open reader".into()
                },
                action: CommandAction::ToggleDetail,
            },
            Command {
                label: if self.unread_only {
                    "Show read and unread".into()
                } else {
                    "Show unread only".into()
                },
                action: CommandAction::ToggleUnreadOnly,
            },
            Command {
                label: "Dismiss selected".into(),
                action: CommandAction::DismissSelected,
            },
            Command {
                label: "Open selected in source".into(),
                action: CommandAction::OpenInSource,
            },
            Command {
                label: "Mark everything read".into(),
                action: CommandAction::MarkAllRead,
            },
            Command {
                label: "Open settings".into(),
                action: CommandAction::ToggleSettings,
            },
            Command {
                label: "Add a source…".into(),
                action: CommandAction::OpenSettingsAddSource,
            },
            Command {
                label: "Search everything".into(),
                action: CommandAction::ToggleSearch,
            },
            Command {
                label: if self.dark {
                    "Switch to light theme".into()
                } else {
                    "Switch to dark theme".into()
                },
                action: CommandAction::ToggleTheme,
            },
            Command {
                label: if self.reduced_motion {
                    "Enable motion".into()
                } else {
                    "Reduce motion".into()
                },
                action: CommandAction::ToggleMotion,
            },
        ];
        for (instance, _, _) in self.rail_sources() {
            // Disabled sources stay out of navigation; they are only
            // reachable through their enable command below.
            let enabled = self
                .config
                .sources
                .get(&instance)
                .is_some_and(|s| s.enabled);
            if enabled {
                commands.push(Command {
                    label: format!("Go to {instance}"),
                    action: CommandAction::SelectSource(Some(instance.clone())),
                });
            }
            let verb = if enabled { "Disable" } else { "Enable" };
            commands.push(Command {
                label: format!("{verb} {instance}"),
                action: CommandAction::ToggleSourceEnabled(instance),
            });
        }
        // One jump command per conversation of the active source —
        // cheap because the roll-ups are already loaded for the rail.
        for conversation in &self.conversations {
            commands.push(Command {
                label: format!("Go to {}", conversation.label),
                action: CommandAction::SelectConversation(Some(
                    conversation.conversation_id.clone(),
                )),
            });
        }
        for (kind, label) in [
            (EventKind::Mention, "mentions"),
            (EventKind::Review, "reviews"),
            (EventKind::Ci, "CI failures"),
            (EventKind::Mail, "mail"),
            (EventKind::Message, "chat"),
        ] {
            commands.push(Command {
                label: format!("Filter {label}"),
                action: CommandAction::ToggleKindFilter(kind),
            });
        }
        commands
    }

    fn palette_filtered(&self) -> Vec<Command> {
        let needle = self.palette_input.trim().to_lowercase();
        self.palette_commands()
            .into_iter()
            .filter(|c| needle.is_empty() || c.label.to_lowercase().contains(&needle))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Elm plumbing
// ---------------------------------------------------------------------------

fn boot() -> (App, Task<Message>) {
    let app = App::new();
    // Start the supervisor once the runtime is up.
    let supervisor = Arc::clone(&app.supervisor);
    let config = app.config.clone();
    let task = Task::perform(
        async move {
            supervisor.apply_config(&config).await;
        },
        |_| Message::Host(HostEvent::SourcesChanged),
    );
    (app, task)
}

fn current_theme(state: &App) -> Theme {
    if state.dark {
        theme::dark_theme()
    } else {
        theme::light_theme()
    }
}

fn subscription(state: &App) -> Subscription<Message> {
    let subs = vec![
        iced::event::listen_with(|event, _status, _window| match event {
            iced::Event::Keyboard(iced::keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                Some(Message::Key {
                    key,
                    command: modifiers.command(),
                })
            }
            _ => None,
        }),
        host_events(Arc::clone(&state.app)),
    ];

    Subscription::batch(subs)
}

/// Identifies the host bridge subscription by service pointer (Iced
/// subscriptions need `Hash` state).
#[derive(Clone)]
struct HostHandle(Arc<AppService>);

impl PartialEq for HostHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HostHandle {}

impl std::hash::Hash for HostHandle {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), state);
    }
}

/// Bridge host events (a tokio broadcast channel) into Iced messages.
fn host_events(app: Arc<AppService>) -> Subscription<Message> {
    Subscription::run_with(HostHandle(app), |host: &HostHandle| {
        let app = Arc::clone(&host.0);
        iced::stream::channel(
            256,
            async move |mut sender: iced::futures::channel::mpsc::Sender<Message>| {
                let mut events = app.subscribe();
                while let Ok(event) = events.recv().await {
                    let _ = sender.send(Message::Host(event)).await;
                }
            },
        )
    })
}

fn update(state: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::Host(event) => {
            if matches!(event, HostEvent::InboxChanged | HostEvent::SourcesChanged) {
                state.reload();
            }
            if matches!(event, HostEvent::Health { .. }) {
                if let Ok(health) = state.app.source_health() {
                    state.health = health;
                }
            }
            if let HostEvent::Auth { instance, prompt } = event {
                // One prompt at a time per app; the modal answers it.
                if state.pending_auth.is_none() {
                    state.pending_auth = Some(PendingAuth {
                        instance,
                        prompt,
                        input: String::new(),
                    });
                }
            }
        }
        Message::ToggleTheme => {
            state.dark = !state.dark;
            state.persist_ui_prefs();
        }
        Message::ToggleReducedMotion => {
            state.reduced_motion = !state.reduced_motion;
            state.persist_ui_prefs();
        }
        Message::SelectSource(source) => {
            state.palette_close_helper();
            state.set_source(source);
        }
        Message::SelectConversation(conversation) => {
            state.palette_close_helper();
            state.set_conversation(conversation);
        }
        Message::LoadMore => {
            state.load_more();
        }
        Message::ToggleKindFilter(kind) => {
            state.kind_filter = if state.kind_filter == Some(kind) {
                None
            } else {
                Some(kind)
            };
            // Folders are a mail scope: leaving the Mail kind (directly,
            // or by toggling Mail off) clears any folder chip so the
            // view can't go empty behind an invisible filter.
            if state.kind_filter != Some(EventKind::Mail) {
                state.folder_filter = None;
            }
            state.selected = 0;
            state.reload();
        }
        Message::SelectFolder(folder) => {
            state.folder_filter = folder;
            // Folders are a mail scope: picking one implies the Mail kind
            // and clears any conversation filter from another scope.
            if state.folder_filter.is_some() {
                state.kind_filter = Some(EventKind::Mail);
                state.conversation = None;
            }
            state.selected = 0;
            state.reload();
        }
        Message::SelectItem(index) => {
            state.selected = index;
            state.set_detail(true);
        }
        Message::MarkAllRead => {
            let _ = state.app.mark_all_read(state.source.as_deref());
            state.reload();
        }
        Message::DismissSelected => {
            if let Some(row) = state.selected_row() {
                let key = one_place_sdk::item::ItemKey::new(&row.instance, &row.native_id);
                let _ = state.app.dismiss(&key);
                state.set_detail(false);
                state.reload();
            }
        }
        Message::Refresh => {
            let supervisor = Arc::clone(&state.supervisor);
            return Task::perform(
                async move {
                    supervisor.refresh(None).await;
                },
                |_| Message::Host(HostEvent::InboxChanged),
            );
        }
        Message::ToggleUnreadOnly => {
            state.unread_only = !state.unread_only;
            state.selected = 0;
            state.reload();
        }
        Message::ToggleSidebar => {
            state.sidebar_open = !state.sidebar_open;
            state.persist_ui_prefs();
        }
        Message::ToggleDetail => {
            let open = !state.detail_open;
            state.set_detail(open);
        }
        Message::OpenInSource => {
            if let Some(url) = state.selected_row().and_then(|row| row.url.clone()) {
                return update(state, Message::OpenUrl(url));
            }
        }
        Message::OpenUrl(url) => one_place_core::auth::open_browser(&url),
        Message::TogglePalette => return state.toggle_palette(),
        Message::PaletteInput(value) => {
            state.palette_input = value;
            state.palette_selected = 0;
        }
        Message::PaletteExecute => {
            let command = state
                .palette_filtered()
                .get(state.palette_selected)
                .cloned();
            if let Some(command) = command {
                let action = command.action.clone();
                state.palette_open = false;
                state.palette_input.clear();
                state.palette_selected = 0;
                return update(state, action.into_message());
            }
        }
        // --- Settings (step 16). -------------------------------------
        Message::ToggleSettings => {
            state.settings_open = !state.settings_open;
        }
        Message::OpenSettingsAddSource => {
            // Ensure-open (never toggle-close): land on the add-source
            // form whatever state Settings was in.
            state.settings_open = true;
            return iced::widget::operation::focus(iced::widget::Id::new(
                SETTINGS_INSTANCE_INPUT_ID,
            ));
        }
        Message::SettingsToggleSource(instance) => {
            state.toggle_source_enabled(&instance);
            return state.apply_config_changes();
        }
        Message::SettingsRemoveSource(instance) => {
            state.remove_source(&instance);
            return state.apply_config_changes();
        }
        Message::SettingsPickPlugin(plugin) => {
            state.settings_form.plugin = plugin;
        }
        Message::SettingsInstanceInput(value) => {
            state.settings_form.instance = value;
        }
        Message::SettingsOptionsInput(value) => {
            state.settings_form.options = value;
        }
        Message::SettingsAddSource => match state.parse_add_source() {
            Ok((name, source_config)) => {
                state.config.sources.insert(name, source_config);
                state.settings_form = AddSourceForm::default();
                return state.apply_config_changes();
            }
            Err(reason) => {
                state.error = Some(reason);
            }
        },
        Message::SettingsApplied => {
            state.reload();
        }
        // --- Auth modal (step 16). -----------------------------------
        Message::AuthInput(value) => {
            if let Some(pending) = state.pending_auth.as_mut() {
                pending.input = value;
            }
        }
        Message::AuthSubmit => {
            let answer = state
                .pending_auth
                .as_ref()
                .map(|pending| pending.input.clone());
            if let (Some(pending), Some(secret)) = (state.pending_auth.take(), answer) {
                if secret.is_empty() {
                    state.pending_auth = Some(pending);
                    state.error = Some("paste the secret first".into());
                    return Task::none();
                }
                let supervisor = Arc::clone(&state.supervisor);
                return Task::perform(
                    async move {
                        supervisor
                            .answer_auth(&pending.instance, AuthAnswer::Secret(secret))
                            .await;
                    },
                    |_| Message::SettingsApplied,
                );
            }
        }
        Message::AuthDismiss => {
            state.pending_auth = None;
        }
        // --- Search (step 17). ---------------------------------------
        Message::ToggleSearch => {
            if state.searching {
                state.searching = false;
                state.search_input.clear();
                state.selected = 0;
                state.reload();
            } else {
                state.searching = true;
                state.search_input.clear();
                // Search ignores the conversation filter (FTS across
                // the whole enabled corpus), so opening it must clear
                // the filter like any other filter change — otherwise
                // the rail keeps highlighting a channel the results
                // ignore. Paging/selection reset mirrors
                // `set_conversation`/`set_source`.
                state.conversation = None;
                state.next_before = None;
                state.exhausted = false;
                state.selected = 0;
                state.reload();
                return iced::widget::operation::focus(iced::widget::Id::new(SEARCH_INPUT_ID));
            }
        }
        Message::SearchInput(value) => {
            state.search_input = value;
            state.selected = 0;
            state.reload();
        }
        Message::ClearSearch => {
            state.searching = false;
            state.search_input.clear();
            state.selected = 0;
            state.reload();
        }
        Message::Key { key, command } => {
            // The palette captures plain typing; everything else is global.
            if state.palette_open {
                return match key {
                    Key::Named(Named::ArrowDown) => {
                        state.palette_move_helper(1);
                        Task::none()
                    }
                    Key::Named(Named::ArrowUp) => {
                        state.palette_move_helper(-1);
                        Task::none()
                    }
                    Key::Named(Named::Enter) => update(state, Message::PaletteExecute),
                    Key::Named(Named::Escape) => {
                        state.palette_close_helper();
                        Task::none()
                    }
                    _ => Task::none(),
                };
            }
            // The search box and settings forms capture plain typing
            // too — a typed "d" must never dismiss an item.
            if state.searching {
                return match key {
                    Key::Named(Named::Escape) => update(state, Message::ClearSearch),
                    Key::Named(Named::ArrowDown) => {
                        state.move_selection(1);
                        Task::none()
                    }
                    Key::Named(Named::ArrowUp) => {
                        state.move_selection(-1);
                        Task::none()
                    }
                    Key::Named(Named::Enter) => {
                        state.set_detail(true);
                        Task::none()
                    }
                    Key::Character(ref ch) if command && ch.as_str() == "k" => {
                        state.toggle_palette()
                    }
                    _ => Task::none(),
                };
            }
            if state.settings_open {
                return match key {
                    Key::Named(Named::Escape) => update(state, Message::ToggleSettings),
                    // Cmd+K must reach the palette from Settings too;
                    // closing settings first keeps one route at a time.
                    Key::Character(ref ch) if command && ch.as_str() == "k" => {
                        state.settings_open = false;
                        state.toggle_palette()
                    }
                    Key::Character(ref ch) if command && ch.as_str() == "," => {
                        update(state, Message::ToggleSettings)
                    }
                    _ => Task::none(),
                };
            }
            match key {
                Key::Named(Named::ArrowDown) => state.move_selection(1),
                Key::Named(Named::ArrowUp) => state.move_selection(-1),
                Key::Named(Named::Enter) => state.set_detail(true),
                Key::Named(Named::Escape) => {
                    if state.detail_open {
                        state.set_detail(false);
                    }
                }
                Key::Character(ref ch) if !command && ch.as_str() == "/" => {
                    return update(state, Message::ToggleSearch);
                }
                Key::Character(ref ch) if command && ch.as_str() == "k" => {
                    return state.toggle_palette();
                }
                Key::Character(ref ch) if command && ch.as_str() == "r" => {
                    return update(state, Message::Refresh);
                }
                Key::Character(ref ch) if command && ch.as_str() == "," => {
                    return update(state, Message::ToggleSettings);
                }
                Key::Character(ref ch) if command && ch.as_str() == "b" => {
                    return update(state, Message::ToggleSidebar);
                }
                Key::Character(ref ch) => match ch.as_str() {
                    "r" => return update(state, Message::Refresh),
                    "d" => return update(state, Message::DismissSelected),
                    "t" => {
                        state.dark = !state.dark;
                        state.persist_ui_prefs();
                    }
                    "u" => return update(state, Message::ToggleUnreadOnly),
                    other => {
                        if let Ok(digit) = other.parse::<usize>() {
                            if (1..=9).contains(&digit) {
                                let index = digit - 1;
                                let sources: Vec<_> = state
                                    .rail_sources()
                                    .into_iter()
                                    .filter(|(name, _, _)| {
                                        state.config.sources.get(name).is_some_and(|s| s.enabled)
                                    })
                                    .collect();
                                if index < sources.len() {
                                    let instance = sources[index].0.clone();
                                    state.set_source(Some(instance));
                                } else {
                                    state.set_source(None);
                                }
                            }
                        }
                    }
                },
                _ => {}
            }
        }
    }
    Task::none()
}

impl CommandAction {
    fn into_message(self) -> Message {
        match self {
            Self::SelectSource(source) => Message::SelectSource(source),
            Self::SelectConversation(conversation) => Message::SelectConversation(conversation),
            Self::ToggleKindFilter(kind) => Message::ToggleKindFilter(kind),
            Self::Refresh => Message::Refresh,
            Self::MarkAllRead => Message::MarkAllRead,
            Self::ToggleTheme => Message::ToggleTheme,
            Self::ToggleMotion => Message::ToggleReducedMotion,
            Self::ToggleSettings => Message::ToggleSettings,
            Self::OpenSettingsAddSource => Message::OpenSettingsAddSource,
            Self::ToggleSearch => Message::ToggleSearch,
            Self::ToggleSidebar => Message::ToggleSidebar,
            Self::ToggleDetail => Message::ToggleDetail,
            Self::ToggleUnreadOnly => Message::ToggleUnreadOnly,
            Self::DismissSelected => Message::DismissSelected,
            Self::OpenInSource => Message::OpenInSource,
            Self::ToggleSourceEnabled(instance) => Message::SettingsToggleSource(instance),
        }
    }
}

impl App {
    fn toggle_palette(&mut self) -> Task<Message> {
        self.palette_open = !self.palette_open;
        if !self.palette_open {
            self.palette_input.clear();
            self.palette_selected = 0;
        }
        if self.palette_open {
            iced::widget::operation::focus(iced::widget::Id::new(PALETTE_INPUT_ID))
        } else {
            Task::none()
        }
    }

    fn palette_close_helper(&mut self) {
        self.palette_open = false;
        self.palette_input.clear();
        self.palette_selected = 0;
    }

    fn palette_move_helper(&mut self, delta: i32) {
        let len = self.palette_filtered().len();
        if len > 0 {
            let next = (self.palette_selected as i32 + delta).rem_euclid(len as i32) as usize;
            self.palette_selected = next;
        }
    }

    /// The `[start, end)` slice of `len` rows (at most `window` tall)
    /// that keeps `selected` visible. The window follows the selection
    /// instead of pinning to the head of the list, so arrowing past
    /// row 9 (or wrapping off the end) never moves the highlight
    /// off-screen. Pure, so the overlay and tests share it.
    fn palette_window(&self, len: usize, window: usize) -> (usize, usize) {
        palette_window(self.palette_selected, len, window)
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

fn view(state: &App) -> Element<'_, Message> {
    let tokens = Tokens::for_theme(&current_theme(state));

    // Routes below the single top strip:
    // - Settings replaces the inbox but keeps the rail drawer available
    //   (Cmd+B) for source orientation.
    // - The reader is a full-window takeover (rail + inbox gone).
    // - Otherwise the inbox is full-width, with the rail drawer laid
    //   over its left edge when the user opts in via Cmd+B.
    let middle = if state.detail_open && !state.settings_open {
        reader_view(state, tokens)
    } else {
        main_row(state, tokens)
    };

    let body = column![top_strip(state, tokens), middle]
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill);

    let base = container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(tokens.bg)),
            text_color: Some(tokens.ink),
            ..Default::default()
        });

    if state.palette_open {
        stack![base, palette_overlay(state, tokens)].into()
    } else if state.pending_auth.is_some() {
        stack![base, auth_modal(state, tokens)].into()
    } else {
        base.into()
    }
}

/// The settings pane: sources with toggles/removal, the Add-source
/// form, and where the config and secrets live.
fn settings_pane<'a>(state: &'a App, t: Tokens) -> Element<'a, Message> {
    let head = row![
        text("Settings").size(15).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text("⌘, to close · changes apply live — no restart")
            .size(12)
            .color(t.faint),
        space::horizontal(),
        button(text("Close ⎋").size(12))
            .on_press(Message::ToggleSettings)
            .padding([6, 10]),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    // One row per configured source.
    let mut source_rows: Vec<Element<'a, Message>> = Vec::new();
    for (instance, source) in &state.config.sources {
        let health = state
            .health
            .iter()
            .find(|(i, _, _)| i == instance)
            .map(|(_, _, s)| *s)
            .unwrap_or(SyncState::Disabled);
        let (state_label, state_color) = match health {
            SyncState::Healthy => ("connected".to_owned(), t.ok),
            SyncState::Syncing => ("syncing".to_owned(), t.warn),
            SyncState::Backoff => ("retrying".to_owned(), t.warn),
            SyncState::NeedsAuth => ("needs login".to_owned(), t.accent),
            SyncState::Disabled => ("off".to_owned(), t.faint),
        };

        let toggle_label = if source.enabled { "On" } else { "Off" };
        let row_el = row![
            column![
                text(instance.clone()).size(13).font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                }),
                text(format!("plugin: {}", source.plugin))
                    .size(11)
                    .color(t.faint),
            ]
            .spacing(1),
            text(state_label).size(11.5).color(state_color),
            space::horizontal(),
            button(text(toggle_label).size(12))
                .on_press(Message::SettingsToggleSource(instance.clone()))
                .padding([5, 12])
                .style(move |_theme: &Theme, _status| button::Style {
                    background: None,
                    border: iced::Border {
                        color: if source.enabled { t.ok } else { t.faint },
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    text_color: if source.enabled { t.ok } else { t.faint },
                    ..Default::default()
                }),
            button(text("Remove").size(12))
                .on_press(Message::SettingsRemoveSource(instance.clone()))
                .padding([5, 12])
                .style(move |_theme: &Theme, _status| button::Style {
                    background: None,
                    border: iced::Border {
                        color: t.danger,
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    text_color: t.danger,
                    ..Default::default()
                }),
        ]
        .spacing(12)
        .align_y(Alignment::Center)
        .padding(Padding {
            top: 8.0,
            right: 10.0,
            bottom: 8.0,
            left: 10.0,
        });
        source_rows.push(container(row_el).into());
    }

    let sources_card = container(
        column!(
            micro_label("Sources", t),
            if source_rows.is_empty() {
                column![text("No sources yet — add one below.")
                    .size(12.5)
                    .color(t.faint)]
            } else {
                column(source_rows)
            }
        )
        .spacing(4),
    )
    .padding(14)
    .width(Length::Fill)
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(t.card)),
        border: iced::Border {
            color: t.line,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    });

    // Plugin chips.
    let chips: Vec<Element<'a, Message>> = KNOWN_PLUGINS
        .iter()
        .map(|plugin| {
            let selected = state.settings_form.plugin == *plugin;
            button(text(*plugin).size(12))
                .on_press(Message::SettingsPickPlugin((*plugin).to_owned()))
                .padding([5, 12])
                .style(move |_theme: &Theme, _status| button::Style {
                    background: if selected {
                        Some(iced::Background::Color(t.selected))
                    } else {
                        None
                    },
                    border: iced::Border {
                        color: if selected { t.ink } else { t.line },
                        width: 1.0,
                        radius: 8.0.into(),
                    },
                    text_color: if selected { t.ink } else { t.dim },
                    ..Default::default()
                })
                .into()
        })
        .collect();

    let form = column![
        micro_label("Add a source", t),
        row(chips).spacing(6),
        text_input(
            "Instance name (e.g. github-work)",
            &state.settings_form.instance
        )
        .id(iced::widget::Id::new(SETTINGS_INSTANCE_INPUT_ID))
        .on_input(Message::SettingsInstanceInput)
        .size(13)
        .padding([8, 10]),
        text_input(
            "Options, comma-separated (base_url=…, tenant_id=…, client_id=…, socket_mode=true)",
            &state.settings_form.options
        )
        .on_input(Message::SettingsOptionsInput)
        .size(13)
        .padding([8, 10]),
        button(text("Add source").size(13).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }))
        .on_press(Message::SettingsAddSource)
        .padding([8, 16])
        .style(move |_theme: &Theme, _status| button::Style {
            background: Some(iced::Background::Color(t.ink)),
            border: iced::Border {
                radius: 9.0.into(),
                ..Default::default()
            },
            text_color: t.panel,
            ..Default::default()
        }),
        column![
            text(format!(
                "Config file: {}",
                one_place_core::config::Config::default_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "unavailable".into())
            ))
            .size(11)
            .color(t.faint),
            text("Tokens live in the OS keychain, never in the config file.")
                .size(11)
                .color(t.faint),
        ]
        .spacing(2),
    ]
    .spacing(8);

    let form_card = container(form)
        .padding(14)
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.card)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..Default::default()
        });

    let body = column![head, sources_card, form_card,]
        .spacing(12)
        .padding(Padding {
            top: 16.0,
            right: 16.0,
            bottom: 16.0,
            left: 16.0,
        })
        .width(Length::Fill)
        .height(Length::Fill);

    container(scrollable(body))
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            ..Default::default()
        })
        .into()
}

/// The auth modal: answers one plugin login prompt. Paste-secret,
/// device-code, and browser flows all surface here.
fn auth_modal<'a>(state: &'a App, t: Tokens) -> Element<'a, Message> {
    let Some(pending) = &state.pending_auth else {
        return space::horizontal().into();
    };

    let title = column![
        micro_label(format!("{} · login", pending.instance), t),
        text("Connect this source").size(15).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
    ]
    .spacing(2);

    let body: Element<'a, Message> = match &pending.prompt {
        AuthPrompt::PasteSecret { label, secret_key } => {
            let _ = secret_key; // stored by the answer path
            column![
                text(label.clone()).size(13).color(t.dim),
                text_input("Paste the token…", &pending.input)
                    .id(iced::widget::Id::new(AUTH_INPUT_ID))
                    .on_input(Message::AuthInput)
                    .on_submit(Message::AuthSubmit)
                    .size(13)
                    .padding([9, 11]),
                row![
                    button(text("Save").size(13).font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    }))
                    .on_press(Message::AuthSubmit)
                    .padding([8, 16]),
                    button(text("Cancel").size(12))
                        .on_press(Message::AuthDismiss)
                        .padding([8, 12]),
                ]
                .spacing(8),
            ]
            .spacing(10)
            .into()
        }
        AuthPrompt::DeviceCode { code, url } => column![
            text("Enter this code at the login page:")
                .size(13)
                .color(t.dim),
            text(code.clone()).size(24).font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            }),
            button(text("Open login page ↗").size(13))
                .on_press(Message::OpenUrl(url.clone()))
                .padding([8, 14]),
            text("This window waits until the login completes.")
                .size(11)
                .color(t.faint),
            button(text("Close").size(12))
                .on_press(Message::AuthDismiss)
                .padding([6, 10]),
        ]
        .spacing(10)
        .into(),
        AuthPrompt::AuthorizeUrl { url } => column![
            text("Your browser opened for sign-in.")
                .size(13)
                .color(t.dim),
            text("Waiting for the redirect to land…")
                .size(12)
                .color(t.faint),
            button(text("Open browser again ↗").size(13))
                .on_press(Message::OpenUrl(url.clone()))
                .padding([8, 14]),
            button(text("Close").size(12))
                .on_press(Message::AuthDismiss)
                .padding([6, 10]),
        ]
        .spacing(10)
        .into(),
    };

    let card = container(column![title, body].spacing(12))
        .padding(18)
        .width(Length::Fixed(420.0))
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 14.0.into(),
            },
            ..Default::default()
        });

    container(container(card).padding(Padding {
        top: 96.0,
        ..Default::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(Color { a: 0.28, ..t.ink })),
        ..Default::default()
    })
    .into()
}

/// Rows shown in the palette at once.
const PALETTE_WINDOW: usize = 9;

/// `[start, end)` window of `window` rows over `len` commands that
/// contains `selected`: pinned to the head while the selection is in
/// the first window, then trailing it, and flush with the tail at the
/// end (wrap-around included — selection 0 after wrapping from the
/// last row returns to the head window).
fn palette_window(selected: usize, len: usize, window: usize) -> (usize, usize) {
    if len == 0 || window == 0 {
        return (0, 0);
    }
    let selected = selected.min(len - 1);
    let start = selected
        .saturating_sub(window - 1)
        .min(len.saturating_sub(window));
    (start, (start + window).min(len))
}

fn palette_overlay(state: &App, t: Tokens) -> Element<'static, Message> {
    let input = text_input("Type a command…", &state.palette_input)
        .id(iced::widget::Id::new(PALETTE_INPUT_ID))
        .on_input(Message::PaletteInput)
        .on_submit(Message::PaletteExecute)
        .size(14)
        .padding([10, 12]);

    let commands = state.palette_filtered();
    let (start, end) = state.palette_window(commands.len(), PALETTE_WINDOW);
    let items: Vec<Element<'static, Message>> = commands[start..end]
        .iter()
        .enumerate()
        .map(|(offset, command)| {
            let i = start + offset;
            let selected = i == state.palette_selected;
            container(text(command.label.clone()).size(13).color(if selected {
                t.ink
            } else {
                t.dim
            }))
            .padding([7, 10])
            .width(Length::Fill)
            .style(move |_theme: &Theme| container::Style {
                background: if selected {
                    Some(iced::Background::Color(t.selected))
                } else {
                    None
                },
                border: iced::Border {
                    radius: 9.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .into()
        })
        .collect();

    let hint = text("↑↓ choose · Enter run · Esc close")
        .size(11)
        .color(t.faint);

    let panel = column![
        input,
        column(items).spacing(2),
        rule::horizontal(1).style(move |_theme: &Theme| rule::Style {
            color: t.line,
            radius: 0.0.into(),
            fill_mode: rule::FillMode::Full,
            snap: true,
        }),
        hint,
    ]
    .spacing(8)
    .padding(12)
    .width(Length::Fixed(420.0));

    let card = container(panel)
        .width(Length::Fixed(420.0))
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 14.0.into(),
            },
            ..Default::default()
        })
        .padding(0);

    container(container(card).padding(Padding {
        top: 76.0,
        ..Default::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(Color { a: 0.28, ..t.ink })),
        ..Default::default()
    })
    .into()
}

/// The single always-on chrome strip. It merges the old header and
/// status bar at the top — the calmest place for it, since the window
/// title and the macOS traffic-light row already live up there, and a
/// bottom strip would fight the reader's scroll end and steal the
/// inbox's tail rows. Left: logo + title. Center/right: the unread
/// summary and per-source health (or the error, in danger). Far right:
/// a quiet ⌘K button so the palette is discoverable without holding
/// any other chrome on screen. Everything else lives behind Cmd+K.
fn top_strip(state: &App, t: Tokens) -> Element<'_, Message> {
    let logo = container(text("1").size(12).font(Font {
        weight: iced::font::Weight::Bold,
        ..Font::DEFAULT
    }))
    .width(Length::Fixed(22.0))
    .height(Length::Fixed(22.0))
    .center(Length::Fixed(22.0))
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(t.ink)),
        border: iced::Border {
            radius: 6.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    let title = text("One Place").size(13).font(Font {
        weight: iced::font::Weight::Bold,
        ..Font::DEFAULT
    });

    // Counts + health, or the error — the strip never drops the
    // error string, it just replaces the summary when one is set.
    let mentions = state.counts.per_kind.get("mention").copied().unwrap_or(0);
    let reviews = state.counts.per_kind.get("review").copied().unwrap_or(0);
    let summary = if let Some(error) = &state.error {
        format!("⚠ {error}")
    } else {
        format!(
            "{} unread · {} mentions · {} review requested",
            state.counts.unread, mentions, reviews
        )
    };
    let summary_color = if state.error.is_some() {
        t.danger
    } else {
        t.dim
    };

    let mut bar = row![
        logo,
        title,
        space::horizontal(),
        text(summary).size(12).color(summary_color),
    ]
    .spacing(10);

    // Per-source health stays inline unless an error is showing —
    // the error wins the strip.
    if state.error.is_none() {
        for (instance, _plugin, health) in &state.health {
            let (glyph, color, suffix) = match health {
                SyncState::Healthy => ("●".to_owned(), t.ok, "connected"),
                SyncState::Syncing => ("◑".to_owned(), t.warn, "syncing"),
                SyncState::Backoff => ("◒".to_owned(), t.warn, "retrying"),
                SyncState::NeedsAuth => ("○".to_owned(), t.accent, "needs login"),
                SyncState::Disabled => ("○".to_owned(), t.faint, "off"),
            };
            bar = bar.push(
                text(format!("{glyph} {instance} {suffix}"))
                    .size(12)
                    .color(color),
            );
        }
    }

    bar = bar.push(
        button(text("⌘K").size(12).color(t.faint))
            .on_press(Message::TogglePalette)
            .padding([3, 8]),
    );

    let bar = bar.spacing(14).align_y(Alignment::Center).padding(Padding {
        top: 6.0,
        right: 14.0,
        bottom: 6.0,
        left: 14.0,
    });

    container(bar)
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

/// The inbox (or Settings) at full width, with the rail drawer
/// stacked over the left edge when open. The drawer is a visual
/// overlay — it never consumes layout width, so the inbox keeps the
/// whole window; a click on the dimmed strip to its right (or Esc /
/// Cmd+B) dismisses it.
fn main_row(state: &App, t: Tokens) -> Element<'_, Message> {
    let base: Element<'_, Message> = if state.settings_open {
        settings_pane(state, t)
    } else {
        inbox_pane(state, t)
    };

    if !state.sidebar_open {
        return base;
    }

    stack![base, rail_drawer(state, t)].into()
}

/// The rail as a left-edge drawer: a fixed-width card layered over
/// the base pane, with a transparent click-catcher strip beside it so
/// clicking outside the drawer closes it.
fn rail_drawer(state: &App, t: Tokens) -> Element<'_, Message> {
    let drawer = container(rail(state, t))
        .width(Length::Fixed(DRAWER_WIDTH))
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        });

    let dismiss = button(space::horizontal())
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(0)
        .style(move |_theme: &Theme, _status| button::Style {
            background: None,
            border: iced::Border::default(),
            ..Default::default()
        })
        .on_press(Message::ToggleSidebar);

    row![drawer, dismiss]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Folder chips for the rail: per-folder unread counts aggregated
/// across the instances in scope, so two mail sources both syncing
/// `inbox` render one chip (per_folder keys are "<instance>\0<folder>").
fn merged_folder_chips(
    source: Option<&str>,
    per_folder: &BTreeMap<String, u64>,
) -> Vec<(String, u64)> {
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    for (key, unread) in per_folder {
        let Some((instance, folder)) = key.split_once('\0') else {
            continue;
        };
        if source.is_some_and(|source| source != instance) {
            continue;
        }
        *merged.entry(folder.to_owned()).or_insert(0) += *unread;
    }
    merged.into_iter().collect()
}

fn rail(state: &App, t: Tokens) -> Element<'_, Message> {
    let src_row = |label: String,
                   dot: Color,
                   count: Option<u64>,
                   health: Option<SyncState>,
                   active: bool,
                   msg: Message,
                   t: Tokens|
     -> Element<'static, Message> {
        let count_el: Element<'static, Message> = match count {
            Some(c) => {
                let zero = c == 0;
                text(if zero { "·".to_owned() } else { c.to_string() })
                    .size(11)
                    .font(Font {
                        weight: iced::font::Weight::Bold,
                        ..Font::DEFAULT
                    })
                    .color(if zero { t.faint } else { t.accent })
                    .into()
            }
            None => space::horizontal().into(),
        };

        // Health dot: solid green for healthy, amber for backoff/syncing,
        // hollow for needs-auth or disabled.
        let (dot_color, dot_hollow) = match health {
            Some(SyncState::Healthy) => (t.ok, false),
            Some(SyncState::Syncing) | Some(SyncState::Backoff) => (t.warn, false),
            Some(SyncState::NeedsAuth) | Some(SyncState::Disabled) => (t.faint, true),
            None => (t.faint, true),
        };
        let _ = dot;

        let dot_el = container(space::horizontal())
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .style(move |_theme: &Theme| container::Style {
                background: if dot_hollow {
                    None
                } else {
                    Some(iced::Background::Color(dot_color))
                },
                border: iced::Border {
                    color: dot_color,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..Default::default()
            });

        let content = row![dot_el, text(label).size(13), space::horizontal(), count_el]
            .spacing(9)
            .align_y(Alignment::Center)
            .width(Length::Fill);

        button(container(content).padding(8))
            .width(Length::Fill)
            .on_press(msg)
            .style(move |_theme: &Theme, _status| button::Style {
                background: if active {
                    Some(iced::Background::Color(t.selected))
                } else {
                    None
                },
                border: iced::Border {
                    radius: 9.0.into(),
                    ..Default::default()
                },
                text_color: if active { t.ink } else { t.dim },
                ..Default::default()
            })
            .into()
    };

    let kind_row = |label: &'static str,
                    kind: EventKind,
                    count: u64,
                    active: bool,
                    t: Tokens|
     -> Element<'static, Message> {
        src_row(
            label.to_owned(),
            t.panel,
            Some(count),
            None,
            active,
            Message::ToggleKindFilter(kind),
            t,
        )
    };

    let total_unread = state.counts.unread;
    let sources = state.rail_sources();

    let mut content = column![
        micro_label("Sources", t),
        src_row(
            "All sources".to_owned(),
            t.ink,
            Some(total_unread),
            None,
            state.source.is_none(),
            Message::SelectSource(None),
            t,
        ),
    ];
    // Soft number shortcuts for the first instances. Disabled sources
    // vanish from navigation (their history stays, per core filtering);
    // they remain re-enableable from Settings and the palette.
    let sources: Vec<_> = sources
        .into_iter()
        .filter(|(name, _, _)| state.config.sources.get(name).is_some_and(|s| s.enabled))
        .collect();
    for (i, (instance, unread, health)) in sources.iter().enumerate() {
        if i < 8 {
            let _ = i;
            content = content.push(src_row(
                instance.clone(),
                t.ink,
                Some(*unread),
                Some(*health),
                state.source.as_deref() == Some(instance.as_str()),
                Message::SelectSource(Some(instance.clone())),
                t,
            ));
        }
    }

    content = content
        .push(space::vertical().height(Length::Fixed(18.0)))
        .push(micro_label("Filters", t))
        .push(kind_row(
            "Mentions",
            EventKind::Mention,
            state.kind_unread("mention"),
            state.kind_filter == Some(EventKind::Mention),
            t,
        ))
        .push(kind_row(
            "Reviews",
            EventKind::Review,
            state.kind_unread("review"),
            state.kind_filter == Some(EventKind::Review),
            t,
        ))
        .push(kind_row(
            "CI failures",
            EventKind::Ci,
            state.kind_unread("ci"),
            state.kind_filter == Some(EventKind::Ci),
            t,
        ))
        .push(kind_row(
            "Mail",
            EventKind::Mail,
            state.kind_unread("mail"),
            state.kind_filter == Some(EventKind::Mail),
            t,
        ))
        .push(kind_row(
            "Chat",
            EventKind::Message,
            state.kind_unread("message"),
            state.kind_filter == Some(EventKind::Message),
            t,
        ));

    // Folder navigation appears only when some source reports folders:
    // "All folders" plus each folder with its unread count. Counts are
    // keyed "<instance>\0<folder>"; the rail aggregates them by folder
    // name for the selected source (or all enabled instances when
    // "All sources" is picked) so shared folder names produce one chip.
    let folder_chips = merged_folder_chips(state.source.as_deref(), &state.counts.per_folder);
    if !folder_chips.is_empty() {
        content = content
            .push(space::vertical().height(Length::Fixed(18.0)))
            .push(micro_label("Folders", t))
            .push(src_row(
                "All folders".to_owned(),
                t.panel,
                Some(state.kind_unread("mail")),
                None,
                state.folder_filter.is_none(),
                Message::SelectFolder(None),
                t,
            ));
        for (folder, unread) in &folder_chips {
            content = content.push(src_row(
                folder.clone(),
                t.panel,
                Some(*unread),
                None,
                state.folder_filter.as_deref() == Some(folder.as_str()),
                Message::SelectFolder(Some(folder.clone())),
                t,
            ));
        }
    }

    // Channels: conversations of the active source. Only renders when
    // the provider populates conversation identity — mock/other
    // plugins keep exactly today's rail.
    if !state.conversations.is_empty() {
        content = content
            .push(space::vertical().height(Length::Fixed(18.0)))
            .push(micro_label("Channels", t))
            .push(src_row(
                "All conversations".to_owned(),
                t.ink,
                None,
                None,
                state.conversation.is_none(),
                Message::SelectConversation(None),
                t,
            ));
        for summary in &state.conversations {
            // Badge: the row helper already renders the count (accent
            // when nonzero), so the label stays plain. Attention
            // (mention/review) outranks the plain unread total — both
            // cannot show in one glyph, and the accent count is the
            // thing that needs you.
            let badge = if summary.attention > 0 {
                summary.attention
            } else {
                summary.unread
            };
            content = content.push(src_row(
                summary.label.clone(),
                t.ink,
                Some(badge.max(0) as u64),
                None,
                state.conversation.as_deref() == Some(summary.conversation_id.as_str()),
                Message::SelectConversation(Some(summary.conversation_id.clone())),
                t,
            ));
        }
    }

    content = content
        .push(space::vertical().height(Length::Fixed(18.0)))
        .push(micro_label("View", t))
        .push(src_row(
            "Unread only".to_owned(),
            t.ink,
            None,
            None,
            state.unread_only,
            Message::ToggleUnreadOnly,
            t,
        ));

    let content = content
        .spacing(2)
        .padding(Padding {
            top: 14.0,
            right: 10.0,
            bottom: 14.0,
            left: 10.0,
        })
        .width(Length::Fixed(DRAWER_WIDTH));

    container(content)
        .width(Length::Fixed(DRAWER_WIDTH))
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            ..Default::default()
        })
        .into()
}

fn micro_label(label: impl Into<String>, t: Tokens) -> Element<'static, Message> {
    text(label.into().to_uppercase())
        .size(10)
        .color(t.faint)
        .into()
}

fn inbox_pane(state: &App, t: Tokens) -> Element<'_, Message> {
    let mut rows: Vec<Element<'_, Message>> = state
        .rows
        .iter()
        .enumerate()
        .map(|(index, item)| inbox_row(index, item, state.selected == index, t))
        .collect();

    // Keyset paging: offer the next page at the bottom of the list.
    // Hidden while searching (search is not paged) and once exhausted.
    if !state.exhausted && !state.rows.is_empty() && !state.searching {
        rows.push(
            button(text("Load more").size(12.5).color(t.dim))
                .on_press(Message::LoadMore)
                .padding([8, 14])
                .width(Length::Fill)
                .style(move |_theme: &Theme, _status| button::Style {
                    background: None,
                    border: iced::Border {
                        color: t.line,
                        width: 1.0,
                        radius: 9.0.into(),
                    },
                    text_color: t.dim,
                    ..Default::default()
                })
                .into(),
        );
    }

    let list = if state.rows.is_empty() {
        column![container(
            column![
                space::vertical().height(Length::Fixed(24.0)),
                text("Nothing needs you.").size(15).font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                }),
                text("Press r to refresh, ⌘K for commands.")
                    .size(12.5)
                    .color(t.faint),
            ]
            .spacing(4)
            .align_x(Alignment::Center),
        )]
        .padding(24)
    } else {
        column(rows)
            .spacing(0)
            .padding(Padding {
                top: 4.0,
                right: 6.0,
                bottom: 4.0,
                left: 6.0,
            })
            .width(Length::Fill)
    };

    let head = if state.searching {
        row![
            text("Search").size(15).font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            }),
            text_input(
                "Search everything — titles and bodies…",
                &state.search_input
            )
            .id(iced::widget::Id::new(SEARCH_INPUT_ID))
            .on_input(Message::SearchInput)
            .size(13.5)
            .padding([7, 11]),
            text(if state.search_input.trim().is_empty() {
                "type to search".to_owned()
            } else {
                format!(
                    "{} result{} · Esc closes",
                    state.search_count,
                    if state.search_count == 1 { "" } else { "s" }
                )
            })
            .size(12)
            .color(t.faint),
            button(text("✕").size(12))
                .on_press(Message::ClearSearch)
                .padding([4, 8]),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
    } else {
        row![
            text("Inbox").size(15).font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            }),
            text(
                "↑↓ navigate · Enter open · u unread-only · d dismiss · \
                 / search · ⌘B sidebar · ⌘K commands · 1–9 sources",
            )
            .size(12)
            .color(t.faint),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
    };

    let body = column![head, scrollable(list).height(Length::Fill)]
        .spacing(10)
        .padding(Padding {
            top: 14.0,
            right: 16.0,
            bottom: 14.0,
            left: 16.0,
        })
        .width(Length::Fill)
        .height(Length::Fill);

    container(body)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            ..Default::default()
        })
        .into()
}

fn inbox_row(index: usize, item: &ItemRow, selected: bool, t: Tokens) -> Element<'_, Message> {
    let unread = item.unread();
    // Unread dot: the accent is reserved for "needs you"; other unread
    // rows get a muted dot.
    let dot_color = if item.attention { t.accent } else { t.dim };
    let marker: Element<'_, Message> = if unread {
        container(space::horizontal())
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(dot_color)),
                border: iced::Border {
                    radius: 4.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .into()
    } else {
        space()
            .width(Length::Fixed(8.0))
            .height(Length::Fixed(8.0))
            .into()
    };

    let avatar_color = t.ink; // per-source colorization lands with real plugins.
    let avatar = container(
        text(item.actor.chars().next().unwrap_or('·').to_string())
            .size(11)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .color(Color::WHITE),
    )
    .width(Length::Fixed(30.0))
    .height(Length::Fixed(30.0))
    .center(Length::Fixed(30.0))
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(avatar_color)),
        border: iced::Border {
            radius: 15.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    let (tag_bg, tag_fg, tag_text): (iced::Color, iced::Color, String) = match item.kind {
        EventKind::Mention => (t.accent_soft, t.accent, "@you".to_owned()),
        EventKind::Review => (t.review, t.ok, "review".to_owned()),
        EventKind::Ci => (t.accent_soft, t.danger, "ci".to_owned()),
        EventKind::Mail => (t.review, t.ok, "mail".to_owned()),
        EventKind::Message => (t.accent_soft, t.dim, "chat".to_owned()),
    };
    let tag_el = container(text(tag_text).size(10.5).font(Font {
        weight: iced::font::Weight::Bold,
        ..Font::DEFAULT
    }))
    .padding([1, 7])
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(tag_bg)),
        border: iced::Border {
            radius: 999.0.into(),
            ..Default::default()
        },
        text_color: Some(tag_fg),
        ..Default::default()
    });

    let head_row = row![
        text(item.title_md.clone()).size(13.5),
        tag_el,
        space::horizontal(),
        text(humanize_age(&item.occurred_at))
            .size(11)
            .color(t.faint),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

    let snippet: String = snippet_of(item);
    // Conversation context when the provider supplies it, else the
    // instance name (today's behaviour for mock/other plugins).
    let context = item
        .context_label
        .clone()
        .unwrap_or_else(|| item.instance.clone());
    let mut meta = row![
        text(item.actor.clone()).size(13).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text(context).size(11).color(t.faint),
        text(humanize_age(&item.occurred_at))
            .size(11)
            .color(t.faint),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    // Replies (thread_id set, and not the thread root itself) get a
    // small marker so a flat inbox page reads as a thread.
    if item
        .thread_id
        .as_deref()
        .is_some_and(|tid| tid != item.native_id)
    {
        meta = meta.push(text("↳ thread").size(11).color(t.faint));
    }
    // Attachment chip: providers (Slack) append 📎 to the body.
    if item.body_md.contains('📎') {
        meta = meta.push(container(text("📎").size(10)).padding([1, 6]).style(
            move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(t.accent_soft)),
                border: iced::Border {
                    radius: 999.0.into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
    }
    let meta: Element<'_, Message> = meta.into();

    let text_col = column![meta, head_row, text(snippet).size(12.5).color(t.dim)]
        .spacing(1)
        .width(Length::Fill);

    let content = row![marker, avatar, text_col]
        .spacing(11)
        .align_y(Alignment::Start)
        .width(Length::Fill)
        .padding(Padding {
            top: 11.0,
            right: 10.0,
            bottom: 11.0,
            left: 8.0,
        });

    let inner = if selected {
        container(content)
            .width(Length::Fill)
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(t.selected)),
                border: iced::Border {
                    color: t.line,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            })
    } else {
        container(content).width(Length::Fill)
    };

    let with_rule = column![
        button(inner)
            .width(Length::Fill)
            .padding(0)
            .on_press(Message::SelectItem(index))
            .style(move |_theme: &Theme, _status| button::Style {
                background: None,
                border: iced::Border::default(),
                ..Default::default()
            }),
        rule::horizontal(1).style(move |_theme: &Theme| rule::Style {
            color: t.line,
            radius: 0.0.into(),
            fill_mode: rule::FillMode::Full,
            snap: true,
        }),
    ]
    .spacing(0)
    .width(Length::Fill);

    with_rule.into()
}

/// The reader: a full-window takeover replacing the inbox row. The
/// whole thread scrolls inside it (the f837887 fix, kept), with a
/// slim back bar across the top — also reachable via Esc or Cmd+K's
/// "Close reader". Opens and closes instantly in both motion modes.
fn reader_view(state: &App, t: Tokens) -> Element<'_, Message> {
    let thread = state
        .detail
        .clone()
        .or_else(|| state.selected_row().map(|row| vec![row.clone()]))
        .unwrap_or_default();

    let back_bar = row![
        button(text("‹ Back").size(12).color(t.dim))
            .on_press(Message::ToggleDetail)
            .padding([4, 8])
            .style(move |_theme: &Theme, _status| button::Style {
                background: None,
                border: iced::Border {
                    color: t.line,
                    width: 1.0,
                    radius: 7.0.into(),
                },
                text_color: t.dim,
                ..Default::default()
            }),
        text("Esc back · ⌘K commands").size(11.5).color(t.faint),
    ]
    .spacing(10)
    .align_y(Alignment::Center);

    if thread.is_empty() {
        let empty = column![
            back_bar,
            container(
                text("Nothing to read — pick an item from the inbox.")
                    .size(13)
                    .color(t.faint),
            )
            .center_x(Length::Fill)
            .padding(Padding {
                top: 32.0,
                ..Default::default()
            }),
        ]
        .spacing(10)
        .padding(Padding {
            top: 12.0,
            right: 16.0,
            bottom: 16.0,
            left: 16.0,
        })
        .width(Length::Fill)
        .height(Length::Fill);

        return container(empty)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(t.panel)),
                ..Default::default()
            })
            .into();
    }

    let root = &thread[0];
    let kind_label = root.kind.label();
    // Conversation context in the header when the provider has one;
    // otherwise the instance name, exactly as before.
    let header_context = root
        .context_label
        .clone()
        .unwrap_or_else(|| root.instance.clone());

    let mut rows: Vec<Element<'_, Message>> = vec![
        micro_label(format!("{kind_label} · {header_context}"), t),
        text(root.title_md.clone())
            .size(15)
            .font(Font {
                weight: iced::font::Weight::Bold,
                ..Font::DEFAULT
            })
            .into(),
        text(format!(
            "{} · {}",
            if root.actor.is_empty() {
                root.instance.clone()
            } else {
                root.actor.clone()
            },
            humanize_age(&root.occurred_at),
        ))
        .size(12.5)
        .color(t.dim)
        .into(),
    ];

    // Root body, rendered as markdown (pre-parsed in `reload_detail` so
    // the element borrows UI state, not a local; the fallback parse of
    // the selected row also happens there — see `reload_detail`).
    let body_card = container(
        scrollable(
            markdown::view(state.detail_md.iter(), current_theme(state)).map(Message::OpenUrl),
        )
        .height(Length::Shrink),
    )
    .padding(Padding {
        top: 12.0,
        right: 14.0,
        bottom: 12.0,
        left: 14.0,
    })
    .width(Length::Fill)
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(t.card)),
        border: iced::Border {
            color: t.line,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    });
    // Mail meta: recipients and folder, from the normalized mail fields.
    if !root.recipients.is_empty() {
        rows.push(
            text(format!("To: {}", root.recipients.join(", ")))
                .size(12)
                .color(t.dim)
                .into(),
        );
    }
    if let Some(folder) = &root.folder {
        rows.push(
            text(format!("Folder: {folder}"))
                .size(12)
                .color(t.faint)
                .into(),
        );
    }
    if !root.attachments.is_empty() {
        let mut attachment_rows: Vec<Element<'_, Message>> = vec![micro_label("Attachments", t)];
        for attachment in &root.attachments {
            let mut label = format!("📎 {}", attachment.name);
            if let Some(size) = attachment.size_bytes {
                label.push_str(&format!(" ({})", humanize_size(size)));
            }
            if let Some(content_type) = &attachment.content_type {
                if !content_type.is_empty() {
                    label.push_str(&format!(" · {content_type}"));
                }
            }
            attachment_rows.push(text(label).size(12.5).color(t.dim).into());
        }
        rows.push(
            container(column(attachment_rows).spacing(3))
                .padding(Padding {
                    top: 10.0,
                    right: 12.0,
                    bottom: 10.0,
                    left: 12.0,
                })
                .width(Length::Fill)
                .style(move |_theme: &Theme| container::Style {
                    background: Some(iced::Background::Color(t.card)),
                    border: iced::Border {
                        color: t.line,
                        width: 1.0,
                        radius: 10.0.into(),
                    },
                    ..Default::default()
                })
                .into(),
        );
    }

    rows.push(body_card.into());

    // Thread replies: rendered as markdown from the pre-parsed
    // `detail_mds` (aligned with `thread` by index); plain-text
    // fallback when the parsed reply is empty or missing.
    for (index, reply_row) in thread.iter().enumerate().skip(1) {
        let body: Element<'_, Message> = match state.detail_mds.get(index) {
            Some(items) if !items.is_empty() => {
                markdown::view(items.iter(), current_theme(state)).map(Message::OpenUrl)
            }
            _ => text(reply_row.body_md.clone())
                .size(12.5)
                .color(t.ink)
                .into(),
        };
        let reply_body = column![
            row![
                text(reply_row.actor.clone()).size(12).font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                }),
                text(humanize_age(&reply_row.occurred_at))
                    .size(11)
                    .color(t.faint),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            body,
        ]
        .spacing(2)
        .padding(Padding {
            top: 8.0,
            right: 12.0,
            bottom: 8.0,
            left: 12.0,
        })
        .width(Length::Fill);

        let reply_card = container(reply_body)
            .width(Length::Fill)
            .style(move |_theme: &Theme| container::Style {
                background: Some(iced::Background::Color(t.card)),
                border: iced::Border {
                    color: t.line,
                    width: 1.0,
                    radius: 10.0.into(),
                },
                ..Default::default()
            });
        rows.push(reply_card.into());
    }

    // Actions. "Open in source" when we have a URL; dismiss always.
    if let Some(url) = root.url.clone() {
        rows.push(
            button(
                text(format!(
                    "Open in {} ↗",
                    if root.instance.is_empty() {
                        "source".to_owned()
                    } else {
                        root.instance.clone()
                    }
                ))
                .size(13)
                .font(Font {
                    weight: iced::font::Weight::Bold,
                    ..Font::DEFAULT
                }),
            )
            .padding([8, 14])
            .style(move |_theme: &Theme, _status| button::Style {
                background: Some(iced::Background::Color(t.ink)),
                border: iced::Border {
                    radius: 9.0.into(),
                    ..Default::default()
                },
                text_color: t.panel,
                ..Default::default()
            })
            .on_press(Message::OpenUrl(url))
            .into(),
        );
    }
    rows.push(
        button(text("Dismiss (d) — hide from inbox").size(12).color(t.dim))
            .padding([6, 10])
            .style(move |_theme: &Theme, _status| button::Style {
                background: None,
                border: iced::Border {
                    color: t.line,
                    width: 1.0,
                    radius: 9.0.into(),
                },
                text_color: t.dim,
                ..Default::default()
            })
            .on_press(Message::DismissSelected)
            .into(),
    );

    // Thread summary line, like the mock's status rows.
    let thread_note = if thread.len() > 1 {
        format!("● {} messages in this thread", thread.len())
    } else {
        "● single message".to_owned()
    };
    rows.push(text(thread_note).size(12.5).color(t.faint).into());

    // Back affordance pinned above the scroll region so it stays
    // visible on long threads; the thread itself scrolls below it.
    rows.insert(0, back_bar.into());

    let content = column(rows)
        .spacing(10)
        .padding(Padding {
            top: 16.0,
            right: 16.0,
            bottom: 16.0,
            left: 16.0,
        })
        .width(Length::Fill);

    // The whole thread scrolls in the takeover — a long Slack/Outlook
    // thread must never be clipped at the window edge.
    container(scrollable(content).height(Length::Fill))
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.panel)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Parse the Add-source options field (`key=value, key=value`) into a
/// plugin options table. Booleans and integers parse as their TOML
/// types; everything else stays a string.
fn parse_options_fields(raw: &str) -> Result<toml::Table, String> {
    let mut options = toml::Table::new();
    for pair in raw.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("options must be `key=value` pairs, got {pair:?}"));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err("empty option key".into());
        }
        let value = value.trim();
        let parsed = if value == "true" {
            toml::Value::Boolean(true)
        } else if value == "false" {
            toml::Value::Boolean(false)
        } else if let Ok(number) = value.parse::<i64>() {
            toml::Value::Integer(number)
        } else {
            toml::Value::String(value.to_owned())
        };
        options.insert(key.to_owned(), parsed);
    }
    Ok(options)
}

/// The keyset cursor pointing just past `row` in inbox order.
///
/// Mirrors the store exactly: `page()` orders by
/// `occurred_at DESC, instance DESC, native_id DESC` over the stored
/// RFC3339-Millis text, and the `before` predicate is the row-value
/// `(occurred_at, instance, native_id) < (?, ?, ?)` against that same
/// text. So the cursor carries the row's `occurred_at` formatted the
/// way the store writes it — `to_rfc3339_opts(SecondsFormat::Millis,
/// true)`, e.g. `2026-12-19T01:02:03.456Z` — plus instance/native_id
/// verbatim. Lexicographic order of that text is chronological order,
/// which is what makes the comparison work.
fn keyset_of(row: &ItemRow) -> Keyset {
    Keyset {
        occurred_at: row
            .occurred_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        instance: row.instance.clone(),
        native_id: row.native_id.clone(),
    }
}

fn snippet_of(item: &ItemRow) -> String {
    let body = &item.body_md;
    let first_line = body.lines().next().unwrap_or("");
    let mut snippet: String = first_line.chars().take(96).collect();
    if first_line.chars().count() > 96 {
        snippet.push('…');
    }
    if snippet.is_empty() {
        "…".to_owned()
    } else {
        snippet
    }
}

fn humanize_age(when: &chrono::DateTime<chrono::Utc>) -> String {
    let delta = chrono::Utc::now() - *when;
    let minutes = delta.num_minutes();
    if minutes < 1 {
        "now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else {
        let hours = minutes / 60;
        if hours < 24 {
            format!("{hours}h")
        } else {
            format!("{}d", hours / 24)
        }
    }
}

/// Attachment size for display: bytes under 1 KB, then KB/MB with one
/// decimal. Negative provider sizes (absent data) read as 0 B.
fn humanize_size(bytes: i64) -> String {
    let bytes = bytes.max(0);
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::{humanize_size, keyset_of, parse_options_fields, App};
    use crate::{AppService, Store, Supervisor};
    use one_place_core::store::ItemRow;
    use one_place_sdk::EventKind;
    use std::sync::Arc;

    // palette_commands only reads plain fields, but App owns a real
    // AppService + Supervisor, so build it over a hermetic temp-dir
    // database — never `Store::open(None)`, which would hit (and
    // migrate) the developer's live user DB. The TempDir handle is
    // leaked on purpose: the store's SQLite file must outlive the App
    // for as long as the test runs, and these short-lived tests exit
    // right after, so the OS reclaims the temp dir.
    fn bare_app() -> App {
        use one_place_core::config::{Config, SourceConfig};
        use std::collections::BTreeMap;
        let mut sources: BTreeMap<String, SourceConfig> = BTreeMap::new();
        sources.insert(
            "slack-acme".into(),
            SourceConfig {
                plugin: "slack".into(),
                enabled: true,
                options: Default::default(),
            },
        );
        sources.insert(
            "demo".into(),
            SourceConfig {
                plugin: "mock".into(),
                enabled: false,
                options: Default::default(),
            },
        );
        let dir = Box::leak(Box::new(tempfile::TempDir::new().expect("temp dir")));
        let store = std::sync::Arc::new(
            Store::open(Some(&dir.path().join("t.sqlite3"))).expect("open temp store"),
        );
        let (service, ingestor) = AppService::with_ingestor(Arc::clone(&store));
        let service = Arc::new(service);
        App {
            app: Arc::clone(&service),
            supervisor: Arc::new(Supervisor::new(
                Arc::clone(&store),
                Arc::clone(&service),
                Arc::new(ingestor),
            )),
            config: Config {
                sources,
                ..Default::default()
            },
            rows: Vec::new(),
            counts: Default::default(),
            health: Vec::new(),
            conversations: Vec::new(),
            detail: None,
            next_before: None,
            exhausted: false,
            searching: false,
            search_input: String::new(),
            search_count: 0,
            source: None,
            conversation: None,
            kind_filter: None,
            folder_filter: None,
            unread_only: false,
            selected: 0,
            detail_open: false,
            detail_md: Vec::new(),
            detail_mds: Vec::new(),
            dark: false,
            reduced_motion: false,
            sidebar_open: true,
            palette_open: false,
            palette_input: String::new(),
            palette_selected: 0,
            settings_open: false,
            settings_form: Default::default(),
            pending_auth: None,
            error: None,
        }
    }

    fn labels(app: &App) -> Vec<String> {
        app.palette_commands()
            .into_iter()
            .map(|c| c.label)
            .collect()
    }

    #[test]
    fn palette_covers_shell_and_reader_toggles() {
        let mut app = bare_app();
        let ls = labels(&app);
        for expected in [
            "Hide sidebar",
            "Open reader",
            "Show unread only",
            "Dismiss selected",
            "Open selected in source",
            "Add a source…",
            "Go to slack-acme",
            "Disable slack-acme",
        ] {
            assert!(
                ls.iter().any(|l| l == expected),
                "missing {expected:?} in {ls:?}"
            );
        }
        app.sidebar_open = false;
        app.detail_open = true;
        app.unread_only = true;
        let ls = labels(&app);
        for expected in ["Show sidebar", "Close reader", "Show read and unread"] {
            assert!(
                ls.iter().any(|l| l == expected),
                "missing {expected:?} in {ls:?}"
            );
        }
    }

    #[test]
    fn palette_hides_disabled_sources_from_navigation() {
        let app = bare_app();
        let cmds = app.palette_commands();
        assert!(
            !cmds.iter().any(|c| c.label == "Go to demo"),
            "disabled source must not be navigable: {:?}",
            cmds.iter().map(|c| &c.label).collect::<Vec<_>>()
        );
        assert!(
            cmds.iter().any(|c| c.label == "Enable demo"
                && matches!(c.action, super::CommandAction::ToggleSourceEnabled(ref i) if i == "demo")),
            "disabled source needs an Enable command"
        );
    }

    #[test]
    fn add_source_command_opens_settings_instead_of_toggling() {
        let app = bare_app();
        let add = app
            .palette_commands()
            .into_iter()
            .find(|c| c.label == "Add a source…")
            .expect("add-source command exists");
        assert!(
            matches!(add.action, super::CommandAction::OpenSettingsAddSource),
            "must ensure-open, not toggle: {:?}",
            add.action
        );
        assert!(matches!(
            add.action.clone().into_message(),
            super::Message::OpenSettingsAddSource
        ));

        // From either starting state it ends with Settings open.
        let mut from_closed = bare_app();
        let _ = super::update(&mut from_closed, super::Message::OpenSettingsAddSource);
        assert!(from_closed.settings_open);
        let mut from_open = bare_app();
        from_open.settings_open = true;
        let _ = super::update(&mut from_open, super::Message::OpenSettingsAddSource);
        assert!(from_open.settings_open, "must not toggle-close");
    }

    #[test]
    fn disabling_active_source_clears_selection() {
        let mut app = bare_app();
        app.source = Some("slack-acme".into());
        app.folder_filter = Some("inbox".into());
        app.selected = 3;
        app.toggle_source_enabled("slack-acme");
        assert!(
            !app.config.sources["slack-acme"].enabled,
            "flag flipped off"
        );
        assert_eq!(app.source, None, "active source cleared on disable");
        assert_eq!(
            app.folder_filter, None,
            "folder scope cleared alongside the disabled source"
        );
        assert_eq!(app.selected, 0);

        // Disabling a different source leaves the selection alone, and
        // re-enabling the active source keeps it selected.
        let mut app = bare_app();
        app.source = Some("slack-acme".into());
        app.folder_filter = Some("inbox".into());
        app.toggle_source_enabled("demo"); // demo starts disabled -> enable
        assert!(app.config.sources["demo"].enabled);
        assert_eq!(app.source.as_deref(), Some("slack-acme"));
        assert_eq!(app.folder_filter.as_deref(), Some("inbox"));

        // Removing the viewed source also clears its folder scope; removing
        // another source keeps both.
        let mut app = bare_app();
        app.source = Some("slack-acme".into());
        app.folder_filter = Some("inbox".into());
        app.selected = 2;
        app.remove_source("slack-acme");
        assert!(!app.config.sources.contains_key("slack-acme"));
        assert_eq!(app.source, None, "active source cleared on removal");
        assert_eq!(app.folder_filter, None, "folder scope cleared on removal");
        assert_eq!(app.selected, 0);

        let mut app = bare_app();
        app.source = Some("slack-acme".into());
        app.folder_filter = Some("inbox".into());
        app.remove_source("demo");
        assert!(!app.config.sources.contains_key("demo"));
        assert_eq!(app.source.as_deref(), Some("slack-acme"));
        assert_eq!(app.folder_filter.as_deref(), Some("inbox"));
    }

    #[test]
    fn folder_chips_merge_across_instances_by_folder_name() {
        use std::collections::BTreeMap;
        let per_folder = BTreeMap::from([
            ("mail-a\0inbox".to_owned(), 2),
            ("mail-b\0inbox".to_owned(), 3),
            ("mail-b\0sentitems".to_owned(), 1),
            ("malformed-key".to_owned(), 9),
        ]);
        assert_eq!(
            super::merged_folder_chips(None, &per_folder),
            vec![("inbox".to_owned(), 5), ("sentitems".to_owned(), 1)]
        );
        assert_eq!(
            super::merged_folder_chips(Some("mail-a"), &per_folder),
            vec![("inbox".to_owned(), 2)]
        );
        assert!(super::merged_folder_chips(Some("other"), &per_folder).is_empty());
    }

    #[test]
    fn enabled_filter_is_explicit_and_empty_means_nothing() {
        let app = bare_app();
        // slack-acme on, demo off in the bare fixture.
        assert_eq!(
            app.enabled_instance_filter(),
            Some(vec!["slack-acme".to_owned()])
        );
        let all_off = {
            let mut app = bare_app();
            app.config
                .sources
                .values_mut()
                .for_each(|s| s.enabled = false);
            app
        };
        assert_eq!(
            all_off.enabled_instance_filter(),
            Some(vec![]),
            "all disabled must pass an explicit empty allowlist"
        );
        // The query the reload path actually runs carries it.
        assert_eq!(all_off.page_query().enabled_instances, Some(vec![]));
    }

    #[test]
    fn unified_reload_hides_disabled_and_all_disabled_shows_nothing() {
        use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
        use one_place_sdk::{new_snapshot_id, PluginOutput, SyncBatch};

        let mut app = bare_app();
        let (_, ingestor) = AppService::with_ingestor(Arc::clone(app.app.store()));
        let item = |instance: &str, native: &str, title: &str| {
            let mut item = Item::new(ItemKey::new(instance, native), EventKind::Message);
            item.title = title.to_owned();
            item.actor = "Wael".into();
            item.body = Body::plain("body");
            item.occurred_at = "2026-01-01T00:00:00.000Z".parse().unwrap();
            item
        };
        ingestor
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "slack-acme",
                    Some(new_snapshot_id()),
                    vec![item("slack-acme", "1", "on item")],
                    vec![],
                    None,
                )
                .unwrap(),
            ))
            .unwrap();
        ingestor
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "demo",
                    Some(new_snapshot_id()),
                    vec![item("demo", "2", "off item")],
                    vec![],
                    None,
                )
                .unwrap(),
            ))
            .unwrap();

        // Unified view: only the enabled source's row and counts show.
        app.reload();
        assert_eq!(app.rows.len(), 1);
        assert_eq!(app.rows[0].instance, "slack-acme");
        assert_eq!(app.counts.total, 1);
        assert_eq!(app.counts.per_instance.get("demo"), None);

        // Search goes through the same SQL filter (picks up "off item"
        // only via the disabled instance, so it must come back empty).
        app.searching = true;
        app.search_input = "item".into();
        app.reload();
        assert_eq!(app.rows.len(), 1, "search hides disabled hits too");
        app.searching = false;
        app.search_input.clear();

        // Disable everything: the unified inbox is empty, not flooded.
        app.config
            .sources
            .values_mut()
            .for_each(|s| s.enabled = false);
        app.reload();
        assert!(app.rows.is_empty(), "all-disabled shows nothing");
        assert_eq!(app.counts.total, 0);
    }

    #[test]
    fn unified_reload_hides_disabled_source_conversations() {
        use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
        use one_place_sdk::{new_snapshot_id, PluginOutput, SyncBatch};

        let mut app = bare_app();
        let (_, ingestor) = AppService::with_ingestor(Arc::clone(app.app.store()));
        let item = |instance: &str, native: &str, conv: &str, label: &str| {
            let mut item = Item::new(ItemKey::new(instance, native), EventKind::Message);
            item.title = "t".into();
            item.actor = "Wael".into();
            item.body = Body::plain("body");
            item.conversation_id = Some(conv.into());
            item.context_label = Some(label.into());
            item.occurred_at = "2026-01-01T00:00:00.000Z".parse().unwrap();
            item
        };
        ingestor
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "slack-acme",
                    Some(new_snapshot_id()),
                    vec![item("slack-acme", "1", "C-on", "#on")],
                    vec![],
                    None,
                )
                .unwrap(),
            ))
            .unwrap();
        ingestor
            .handle(PluginOutput::Batch(
                SyncBatch::new(
                    "demo",
                    Some(new_snapshot_id()),
                    vec![item("demo", "2", "C-off", "#off")],
                    vec![],
                    None,
                )
                .unwrap(),
            ))
            .unwrap();

        // Unified view (source = None): the disabled source's channel
        // must not appear in the rail roll-up — selecting it used to
        // open an empty inbox (page_query restricts to enabled).
        app.reload();
        let ids: Vec<&str> = app
            .conversations
            .iter()
            .map(|c| c.conversation_id.as_str())
            .collect();
        assert_eq!(ids, vec!["C-on"], "disabled channel leaked: {ids:?}");

        // Every source disabled: the rail is empty, not flooded.
        app.config
            .sources
            .values_mut()
            .for_each(|s| s.enabled = false);
        app.reload();
        assert!(app.conversations.is_empty(), "all-disabled rail is empty");
    }

    #[test]
    fn opening_search_clears_conversation_filter() {
        let mut app = bare_app();
        app.conversation = Some("C1".into());
        app.selected = 3;
        app.exhausted = true;

        let _ = super::update(&mut app, super::Message::ToggleSearch);
        assert!(app.searching, "search opened");
        assert_eq!(
            app.conversation, None,
            "opening search clears the conversation filter (search ignores it)"
        );
        assert_eq!(app.selected, 0, "selection reset");
        assert_eq!(
            app.page_query().conversation_id,
            None,
            "page query no longer carries the stale filter"
        );

        // Exiting search need not restore the filter.
        let _ = super::update(&mut app, super::Message::ToggleSearch);
        assert!(!app.searching);
        assert_eq!(app.conversation, None);
    }

    #[test]
    fn palette_window_follows_selection() {
        use super::palette_window;
        // Head pinned while selection is inside the first window.
        assert_eq!(palette_window(0, 20, 9), (0, 9));
        assert_eq!(palette_window(8, 20, 9), (0, 9));
        // Trails the selection past the head window...
        assert_eq!(palette_window(9, 20, 9), (1, 10));
        assert_eq!(palette_window(15, 20, 9), (7, 16));
        // ...flush with the tail at the end...
        assert_eq!(palette_window(19, 20, 9), (11, 20));
        // ...and wrap-around back to 0 returns to the head window.
        assert_eq!(palette_window(0, 20, 9), (0, 9));
        // Short lists render whole; empty lists render nothing.
        assert_eq!(palette_window(2, 3, 9), (0, 3));
        assert_eq!(palette_window(0, 0, 9), (0, 0));

        // And through the App method the overlay actually uses.
        let mut app = bare_app();
        app.palette_selected = 12;
        let (start, end) = app.palette_window(20, 9);
        assert!(start <= 12 && 12 < end, "selection {start}..{end} holds 12");
    }

    #[test]
    fn attachment_sizes_humanize() {
        assert_eq!(humanize_size(0), "0 B");
        assert_eq!(humanize_size(512), "512 B");
        assert_eq!(humanize_size(1536), "1.5 KB");
        assert_eq!(humanize_size(123_456), "120.6 KB");
        assert_eq!(humanize_size(1_572_864), "1.5 MB");
        assert_eq!(humanize_size(-9), "0 B");
    }

    #[test]
    fn options_fields_parse_types_and_skip_empties() {
        let table = parse_options_fields(
            "base_url=https://gitlab.example.com, socket_mode=true, poll_secs=45, , x=1",
        )
        .unwrap();
        assert_eq!(
            table.get("base_url").and_then(|v| v.as_str()),
            Some("https://gitlab.example.com")
        );
        assert_eq!(
            table.get("socket_mode").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            table.get("poll_secs").and_then(|v| v.as_integer()),
            Some(45)
        );
        assert_eq!(table.len(), 4, "the empty pair is skipped");
    }

    fn row(instance: &str, native_id: &str, occurred_at: &str) -> ItemRow {
        ItemRow {
            instance: instance.to_owned(),
            native_id: native_id.to_owned(),
            kind: EventKind::Message,
            actor: "Wael".into(),
            title_md: "t".into(),
            body_md: "b".into(),
            url: None,
            thread_id: None,
            thread_order: None,
            conversation_id: None,
            context_label: None,
            version: 1,
            source_unread: true,
            attention: false,
            occurred_at: occurred_at.parse().unwrap(),
            first_seen_at: occurred_at.parse().unwrap(),
            read_below_version: 0,
            dismissed_at: None,
            folder: None,
            recipients: Vec::new(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn keyset_of_matches_store_text_format() {
        // The store persists occurred_at as RFC3339 with exactly
        // millisecond precision (`2026-12-19T01:02:03.456Z`); the
        // cursor must reproduce that text, or the `<` row-value
        // predicate would skip/duplicate a boundary row.
        let r = row("slack", "C1:1000", "2026-12-19T01:02:03.456Z");
        let k = keyset_of(&r);
        assert_eq!(k.occurred_at, "2026-12-19T01:02:03.456Z");
        assert_eq!(k.instance, "slack");
        assert_eq!(k.native_id, "C1:1000");
    }

    #[test]
    fn keyset_of_truncates_to_millis_like_the_store() {
        // Stored rows are normalized to millisecond precision on
        // write; a sub-millisecond occurred_at must format the same
        // way (round-trip: parse the cursor text back, re-format,
        // get the same text).
        let r = row("slack", "1", "2026-12-19T01:02:03.456789Z");
        let k = keyset_of(&r);
        assert_eq!(k.occurred_at, "2026-12-19T01:02:03.456Z");
        let reparsed: ItemRow = row("slack", "1", &k.occurred_at);
        assert_eq!(keyset_of(&reparsed), k, "cursor is a fixed point");
    }

    #[test]
    fn keyset_ordering_matches_inbox_order() {
        // Inbox order is occurred_at DESC, instance DESC, native_id
        // DESC; the `before` predicate `(ts, instance, native) < cursor`
        // must therefore select exactly the rows after the cursor row.
        let cursor = keyset_of(&row("slack", "C2:9", "2026-12-19T01:00:00.000Z"));
        let triple = |k: &one_place_core::store::Keyset| {
            (
                k.occurred_at.clone(),
                k.instance.clone(),
                k.native_id.clone(),
            )
        };
        // Rows AFTER the cursor in inbox (DESC) order have SMALLER
        // triples — that is exactly what the `<` predicate selects.
        let after: Vec<_> = [
            // older timestamp
            row("slack", "C9:1", "2026-12-19T00:59:59.999Z"),
            // same timestamp, instance sorts before "slack"
            row("slac", "C1:1", "2026-12-19T01:00:00.000Z"),
            // same ts+instance, native_id sorts before the cursor's
            row("slack", "C2:0", "2026-12-19T01:00:00.000Z"),
        ]
        .iter()
        .map(keyset_of)
        .filter(|k| triple(k) < triple(&cursor))
        .collect();
        assert_eq!(after.len(), 3, "all later rows pass the predicate");

        // Rows BEFORE the cursor (already on page 1) plus the cursor
        // row itself must NOT pass: strict `<` excludes the boundary.
        let before_cursor: Vec<_> = [
            // the cursor row itself
            row("slack", "C2:9", "2026-12-19T01:00:00.000Z"),
            // newer timestamp
            row("slack", "C1:1", "2026-12-19T01:00:00.001Z"),
            // same ts+instance, native_id sorts after the cursor's
            row("slack", "C2:a", "2026-12-19T01:00:00.000Z"),
        ]
        .iter()
        .map(keyset_of)
        .filter(|k| triple(k) < triple(&cursor))
        .collect();
        assert!(
            before_cursor.is_empty(),
            "cursor and earlier rows are excluded: {before_cursor:?}"
        );
    }

    #[test]
    fn options_fields_reject_garbage() {
        assert!(parse_options_fields("nope").is_err());
        assert!(parse_options_fields("=x").is_err());
        assert!(parse_options_fields("").unwrap().is_empty());
    }

    #[test]
    fn reader_open_and_close_are_instant_and_scrollable_in_takeover() {
        use one_place_sdk::item::{Body, EventKind, Item, ItemKey};
        use one_place_sdk::{new_snapshot_id, PluginOutput, SyncBatch};

        // Either motion mode opens/closes the reader instantly: the
        // slide animation is gone, so `reduced_motion` no longer
        // gates anything.
        for reduced in [false, true] {
            let mut app = bare_app();
            app.reduced_motion = reduced;
            let (_, ingestor) = AppService::with_ingestor(Arc::clone(app.app.store()));
            let mut item = Item::new(ItemKey::new("slack-acme", "1"), EventKind::Message);
            item.title = "hello".into();
            item.actor = "Wael".into();
            item.body = Body::plain("body");
            item.occurred_at = "2026-01-01T00:00:00.000Z".parse().unwrap();
            ingestor
                .handle(PluginOutput::Batch(
                    SyncBatch::new(
                        "slack-acme",
                        Some(new_snapshot_id()),
                        vec![item],
                        vec![],
                        None,
                    )
                    .unwrap(),
                ))
                .unwrap();
            app.reload();
            app.set_detail(true);
            assert!(app.detail_open, "reader opens (reduced={reduced})");
            assert!(
                app.detail.is_some(),
                "thread card loads for the takeover (reduced={reduced})"
            );
            app.set_detail(false);
            assert!(!app.detail_open && app.detail.is_none());
        }
    }

    #[test]
    fn reader_esc_and_palette_close() {
        use iced::keyboard::key::{Key, Named};

        let mut app = bare_app();
        app.detail_open = true;
        // Esc closes the reader (back affordance parity).
        let _ = super::update(
            &mut app,
            super::Message::Key {
                key: Key::Named(Named::Escape),
                command: false,
            },
        );
        assert!(!app.detail_open, "Esc closes the reader");

        // Cmd+K must offer "Close reader" and executing it closes.
        let mut app = bare_app();
        app.detail_open = true;
        let cmd = app
            .palette_commands()
            .into_iter()
            .find(|c| c.label == "Close reader")
            .expect("Close reader command");
        let _ = super::update(&mut app, cmd.action.into_message());
        assert!(!app.detail_open, "palette Close reader closes it");
    }

    #[test]
    fn rail_drawer_toggle_via_cmd_b_and_palette() {
        use iced::keyboard::key::Key;

        let mut app = bare_app();
        assert!(app.sidebar_open, "drawer starts open (first run)");
        let _ = super::update(
            &mut app,
            super::Message::Key {
                key: Key::Character("b".into()),
                command: true,
            },
        );
        assert!(!app.sidebar_open, "Cmd+B hides the drawer");
        // Palette label follows state.
        let ls = labels(&app);
        assert!(ls.iter().any(|l| l == "Show sidebar"), "{ls:?}");

        // Cmd+K 'Hide sidebar' when open.
        let mut app = bare_app();
        let cmd = app
            .palette_commands()
            .into_iter()
            .find(|c| c.label == "Hide sidebar")
            .expect("Hide sidebar command");
        let _ = super::update(&mut app, cmd.action.into_message());
        assert!(!app.sidebar_open);
    }
}
