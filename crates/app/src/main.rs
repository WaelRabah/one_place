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

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use iced::animation::{Animation, Easing};
use iced::futures::SinkExt;
use iced::keyboard::key::{Key, Named};
use iced::time::Instant;
use iced::widget::{
    button, column, container, markdown, row, rule, scrollable, space, stack, text, text_input,
};
use iced::{Alignment, Color, Element, Font, Length, Padding, Subscription, Task, Theme};

use one_place_core::app_service::{AppService, HostEvent};
use one_place_core::config::{Config, SourceConfig};
use one_place_core::store::{Counts, ItemRow, Keyset, PageQuery, Store};
use one_place_core::supervisor::Supervisor;
use one_place_core::triage::TriageAction;
use one_place_sdk::{AuthAnswer, AuthPrompt, Cursor, EventKind, SyncState};

use theme::Tokens;

/// Rail width from `mock.html` (`grid-template-columns: 190px 1fr 320px`).
const RAIL_WIDTH: f32 = 190.0;
const DETAIL_WIDTH: f32 = 320.0;
const PAGE_SIZE: u32 = 100;

const PALETTE_INPUT_ID: &str = "palette-input";
const AUTH_INPUT_ID: &str = "auth-input";
const SEARCH_INPUT_ID: &str = "search-input";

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

/// Legacy single-folder graph-mail sources and the folder their
/// pre-multi-folder rows belong under, resolved per source in order:
///
/// 1. the source's legacy `folder` option (trimmed), when set;
/// 2. else `inbox` — the historical default — when the source has no
///    usable `folders` option (a legacy single-folder config);
/// 3. else the folder recorded in the instance's stored cursor
///    (via [`one_place_graph_mail::legacy_folder_from_cursor`]: the
///    `legacy_folder` marker, else the top-level delta link's URL).
///    When no cursor names an owner the source is SKIPPED (with a
///    warning): its NULL-folder rows stay NULL rather than being
///    misfiled under `inbox`, until the cursor records one.
///
/// Migration 0003 leaves legacy mail folders NULL because SQL cannot
/// know this value; `App::new` backfills from here at open.
/// `cursors` maps instance name -> stored cursor.
fn legacy_graph_mail_folders(
    config: &Config,
    cursors: &BTreeMap<String, Cursor>,
) -> Vec<(String, String)> {
    config
        .sources
        .iter()
        .filter(|(_, source)| source.plugin == "graph-mail")
        .filter_map(|(instance, source)| {
            legacy_folder_for(instance, source, cursors.get(instance))
                .map(|folder| (instance.clone(), folder))
        })
        .collect()
}

/// One graph-mail source's legacy folder; see
/// [`legacy_graph_mail_folders`] for the resolution order.
fn legacy_folder_for(
    instance: &str,
    source: &SourceConfig,
    cursor: Option<&Cursor>,
) -> Option<String> {
    // 1. Explicit legacy `folder` option still configured.
    if let Some(folder) = source
        .options
        .get("folder")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|folder| !folder.is_empty())
    {
        return Some(folder.to_owned());
    }
    // 2. Legacy single-folder config (no usable `folders` option):
    //    the historical default.
    if configured_folders(&source.options).is_empty() {
        return Some("inbox".to_owned());
    }
    // 3. `folders` configured and `folder` dropped: only the stored
    //    cursor can name the owner. Never assume `inbox` — a wrong
    //    guess stamps another folder's NULL rows under inbox.
    let folder = cursor.and_then(one_place_graph_mail::legacy_folder_from_cursor);
    if folder.is_none() {
        tracing::warn!(
            instance,
            "graph-mail legacy folder unknown; its NULL-folder mail rows \
             stay NULL until the cursor records an owner"
        );
    }
    folder
}

/// Non-blank folder names in a `folders` option (trimmed); empty when
/// the option is absent, not an array, or holds no usable names.
fn configured_folders(options: &toml::Table) -> Vec<String> {
    options
        .get("folders")
        .and_then(|value| value.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str())
                .map(str::trim)
                .filter(|folder| !folder.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Stamp NULL-folder legacy mail rows with each graph-mail source's
/// legacy folder. Best effort per source: a failure logs and moves
/// on, since the next sync's upserts carry real folders anyway.
fn backfill_legacy_mail_folders(store: &Store, config: &Config) {
    // Cursors are only consulted for sources whose legacy `folder`
    // option was dropped in favour of `folders`; loading them up
    // front keeps the resolution helper pure and unit-testable.
    let mut cursors: BTreeMap<String, Cursor> = BTreeMap::new();
    for instance in config
        .sources
        .iter()
        .filter(|(_, source)| source.plugin == "graph-mail")
        .map(|(instance, _)| instance.clone())
    {
        match store.load_cursor(&instance) {
            Ok(Some(cursor)) => {
                cursors.insert(instance, cursor);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(
                error = %e,
                instance,
                "could not load cursor for legacy mail folder resolution"
            ),
        }
    }
    for (instance, folder) in legacy_graph_mail_folders(config, &cursors) {
        if let Err(e) = store.backfill_legacy_mail_folder(&instance, &folder) {
            tracing::warn!(error = %e, instance, folder, "legacy mail folder backfill failed");
        }
    }
}

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Message {
    Key { key: Key, command: bool },
    Tick,
    Host(HostEvent),
    SelectSource(Option<String>),
    ToggleKindFilter(EventKind),
    SelectFolder(Option<String>),
    LoadOlder,
    SelectItem(usize),
    MarkAllRead,
    Refresh,
    ToggleUnreadOnly,
    OpenUrl(String),
    DismissSelected,
    ToggleTheme,
    ToggleReducedMotion,
    TogglePalette,
    PaletteInput(String),
    PaletteExecute,
    // Settings (step 16).
    ToggleSettings,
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
    ToggleKindFilter(EventKind),
    Refresh,
    MarkAllRead,
    ToggleTheme,
    ToggleMotion,
    ToggleSettings,
    ToggleSearch,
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
    detail: Option<Vec<ItemRow>>,

    /// Full-text search mode (FTS5 across title + body).
    searching: bool,
    search_input: String,
    search_count: u64,

    source: Option<String>,
    kind_filter: Option<EventKind>,
    /// Provider folder scope (mail navigation); `None` spans all folders.
    folder_filter: Option<String>,
    unread_only: bool,
    selected: usize,
    /// The loaded page came back full, so older rows may exist.
    has_older: bool,
    detail_open: bool,
    /// Bool animation projected to a 0.0–1.0 slide factor.
    detail_slide: Animation<bool>,
    /// Parsed markdown of the detail root, rebuilt with `reload_detail`.
    detail_md: Vec<markdown::Item>,
    /// Parsed markdown of each reply, parallel to `detail[1..]`.
    detail_reply_mds: Vec<Vec<markdown::Item>>,

    dark: bool,
    reduced_motion: bool,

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
        // Legacy mail rows kept a NULL folder through migration 0003;
        // stamp each graph-mail instance's with its resolved legacy
        // folder now that the config and cursors are known.
        backfill_legacy_mail_folders(app.store(), &config);
        let dark = config.ui.theme.as_deref() == Some("dark");
        let reduced_motion = config.ui.reduced_motion.unwrap_or(false);

        let mut app_ui = Self {
            app,
            supervisor,
            config,
            rows: Vec::new(),
            counts: Counts::default(),
            health: Vec::new(),
            detail: None,
            searching: false,
            search_input: String::new(),
            search_count: 0,
            source: None,
            kind_filter: None,
            folder_filter: None,
            unread_only: false,
            selected: 0,
            has_older: false,
            detail_open: false,
            detail_slide: Animation::new(false)
                .duration(std::time::Duration::from_millis(220))
                .easing(Easing::EaseOutCubic),
            detail_md: Vec::new(),
            detail_reply_mds: Vec::new(),
            dark,
            reduced_motion,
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

    fn page_query(&self) -> PageQuery {
        PageQuery {
            instance: self.source.clone(),
            kind: self.kind_filter,
            folder: self.folder_filter.clone(),
            unread_only: self.unread_only,
            attention_only: false,
            include_dismissed: false,
            before: None,
            limit: PAGE_SIZE,
        }
    }

    /// Fetch the next keyset page after `last` and append it (deduped by
    /// instance + native_id, defensively). Selection is untouched;
    /// `has_older` tracks whether another page may exist.
    fn load_older(&mut self) {
        let Some(last) = self.rows.last().cloned() else {
            self.has_older = false;
            return;
        };
        let mut query = self.page_query();
        query.before = Some(Keyset {
            occurred_at: one_place_core::store::to_rfc3339(last.occurred_at),
            instance: last.instance.clone(),
            native_id: last.native_id.clone(),
        });
        match self.app.page(&query) {
            Ok(page) => {
                self.has_older = page.len() as u32 >= PAGE_SIZE;
                let mut seen: HashSet<(String, String)> = self
                    .rows
                    .iter()
                    .map(|r| (r.instance.clone(), r.native_id.clone()))
                    .collect();
                for row in page {
                    if seen.insert((row.instance.clone(), row.native_id.clone())) {
                        self.rows.push(row);
                    }
                }
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    /// Re-query everything the UI shows. Cheap, indexed, and the single
    /// source of truth for view state.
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

    fn reload(&mut self) {
        if self.searching && !self.search_input.trim().is_empty() {
            match self.app.search(self.search_input.trim(), 200) {
                Ok(rows) => {
                    if self.selected >= rows.len() {
                        self.selected = rows.len().saturating_sub(1);
                    }
                    self.search_count = rows.len() as u64;
                    // Search results are not keyset pages: never offer
                    // Load older off them (nor carry a stale page flag).
                    self.has_older = false;
                    self.rows = rows;
                    self.error = None;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        } else {
            match self.app.page(&self.page_query()) {
                Ok(rows) => {
                    if self.selected >= rows.len() {
                        self.selected = rows.len().saturating_sub(1);
                    }
                    self.has_older = rows.len() as u32 >= PAGE_SIZE;
                    self.rows = rows;
                    self.error = None;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        if let Ok(counts) = self.app.counts(self.source.as_deref()) {
            self.counts = counts;
        }
        if let Ok(health) = self.app.source_health() {
            self.health = health;
        }
        self.reload_detail();
        self.sync_config_toggle_state();
    }

    fn reload_detail(&mut self) {
        if !self.detail_open {
            self.detail = None;
            self.detail_md = Vec::new();
            self.detail_reply_mds = Vec::new();
            return;
        }
        self.detail = self.selected_row().and_then(|row| {
            self.app
                .thread_for(&row.instance, &row.native_id)
                .ok()
                .filter(|thread| !thread.is_empty())
        });
        // When the thread root can't be loaded (empty or error), fall back
        // to the selected row's own body so the detail pane is not blank.
        let fallback_body = if self.detail.is_none() {
            self.selected_row().map(|row| row.body_md.clone())
        } else {
            None
        };
        self.detail_md = match (&self.detail, fallback_body) {
            (Some(thread), _) => markdown::parse(&thread[0].body_md).collect(),
            (None, Some(body)) => markdown::parse(&body).collect(),
            (None, None) => Vec::new(),
        };
        // Replies render through the same markdown pipeline as the root.
        self.detail_reply_mds = match &self.detail {
            Some(thread) => thread
                .iter()
                .skip(1)
                .map(|reply| markdown::parse(&reply.body_md).collect())
                .collect(),
            None => Vec::new(),
        };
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

    fn clear_active_source(&mut self) {
        self.source = None;
        self.folder_filter = None;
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
        // A folder chip is a mail scope tied to the previous source:
        // switching source (rail or palette) must not leave an
        // invisible folder filter producing an empty view.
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
        if open && self.rows.is_empty() {
            return;
        }
        self.detail_open = open;
        let target = open;
        if self.reduced_motion {
            self.detail_slide = Animation::new(target);
        } else {
            self.detail_slide.go_mut(target, Instant::now());
        }
        if open {
            if let Some(row) = self.selected_row() {
                // Opening a conversation marks the whole thread read, not
                // just the row under the cursor.
                let _ = self.app.triage_thread(
                    &row.instance.clone(),
                    &row.native_id.clone(),
                    TriageAction::Read,
                );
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
                label: "Mark everything read".into(),
                action: CommandAction::MarkAllRead,
            },
            Command {
                label: "Open settings".into(),
                action: CommandAction::ToggleSettings,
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
            commands.push(Command {
                label: format!("Go to {instance}"),
                action: CommandAction::SelectSource(Some(instance)),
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
    let mut subs = vec![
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

    // The animation clock runs only while the detail pane is sliding.
    if state.detail_slide.is_animating(Instant::now()) {
        subs.push(iced::time::every(std::time::Duration::from_millis(16)).map(|_| Message::Tick));
    }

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
        Message::Tick => {}
        Message::ToggleTheme => {
            state.dark = !state.dark;
            state.persist_ui_prefs();
        }
        Message::ToggleReducedMotion => {
            state.reduced_motion = !state.reduced_motion;
            if state.reduced_motion {
                state.detail_slide = Animation::new(state.detail_open);
            }
            state.persist_ui_prefs();
        }
        Message::SelectSource(source) => {
            state.palette_close_helper();
            state.set_source(source);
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
            // Folders are a mail scope: picking one implies the Mail kind.
            if state.folder_filter.is_some() {
                state.kind_filter = Some(EventKind::Mail);
            }
            state.selected = 0;
            state.reload();
        }
        Message::LoadOlder => {
            state.load_older();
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
                // Search spans all folders and has no folder predicate:
                // drop any active folder chip so it does not stay
                // highlighted while results come from everywhere.
                state.folder_filter = None;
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
                    Key::Character(ref ch)
                        if command && (ch.as_str() == "," || ch.as_str() == "k") =>
                    {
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
                                let sources = state.rail_sources();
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
            Self::ToggleKindFilter(kind) => Message::ToggleKindFilter(kind),
            Self::Refresh => Message::Refresh,
            Self::MarkAllRead => Message::MarkAllRead,
            Self::ToggleTheme => Message::ToggleTheme,
            Self::ToggleMotion => Message::ToggleReducedMotion,
            Self::ToggleSettings => Message::ToggleSettings,
            Self::ToggleSearch => Message::ToggleSearch,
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
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

fn view(state: &App) -> Element<'_, Message> {
    let tokens = Tokens::for_theme(&current_theme(state));

    // Settings is a route, not an overlay: the rail stays for
    // orientation, the inbox pane swaps for the settings pane.
    let middle = if state.settings_open {
        settings_pane(state, tokens)
    } else {
        main_row(state, tokens)
    };

    let body = column![header(state, tokens), middle, status_bar(state, tokens),]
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

fn palette_overlay(state: &App, t: Tokens) -> Element<'static, Message> {
    let input = text_input("Type a command…", &state.palette_input)
        .id(iced::widget::Id::new(PALETTE_INPUT_ID))
        .on_input(Message::PaletteInput)
        .on_submit(Message::PaletteExecute)
        .size(14)
        .padding([10, 12]);

    let commands = state.palette_filtered();
    let items: Vec<Element<'static, Message>> = commands
        .iter()
        .enumerate()
        .take(9)
        .map(|(i, command)| {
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

fn header(state: &App, t: Tokens) -> Element<'_, Message> {
    let logo = container(text("1").size(13).font(Font {
        weight: iced::font::Weight::Bold,
        ..Font::DEFAULT
    }))
    .width(Length::Fixed(26.0))
    .height(Length::Fixed(26.0))
    .center(Length::Fixed(26.0))
    .style(move |_theme: &Theme| container::Style {
        background: Some(iced::Background::Color(t.ink)),
        border: iced::Border {
            radius: 8.0.into(),
            ..Default::default()
        },
        ..Default::default()
    });

    let titles = column![
        text("One Place").size(15).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text("Everything that needs you, in one window").size(12),
    ]
    .spacing(0);

    let theme_label = if state.dark {
        "☀ Light (t)"
    } else {
        "☾ Dark (t)"
    };
    let motion_label = if state.reduced_motion {
        "Motion: off"
    } else {
        "Motion: on"
    };

    let bar = row![
        logo,
        titles,
        space::horizontal(),
        button(text("⌕ Search (/)").size(12)).on_press(Message::ToggleSearch),
        button(text("⌘K Commands").size(12)).on_press(Message::TogglePalette),
        button(text("⟳ Refresh (r)").size(12)).on_press(Message::Refresh),
        button(text(motion_label).size(12))
            .on_press(Message::ToggleReducedMotion)
            .padding([6, 10]),
        button(text(theme_label).size(12))
            .on_press(Message::ToggleTheme)
            .padding([6, 10]),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .padding(Padding {
        top: 12.0,
        right: 18.0,
        bottom: 12.0,
        left: 18.0,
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

fn main_row(state: &App, t: Tokens) -> Element<'_, Message> {
    let progress = state
        .detail_slide
        .interpolate(0.0f32, 1.0f32, Instant::now());
    let detail_width = if state.reduced_motion {
        if state.detail_open {
            DETAIL_WIDTH
        } else {
            0.0
        }
    } else {
        DETAIL_WIDTH * progress
    };

    let mut panes: Vec<Element<'_, Message>> = vec![rail(state, t), inbox_pane(state, t)];

    if detail_width > 0.5 {
        panes.push(detail_pane(state, t, detail_width));
    }

    row(panes)
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// Folder chips for the rail: driven by per-folder totals (so a folder
/// stays on the rail once all its mail is read), with the unread sum
/// from `per_folder` as the badge (0 for a read-only folder, which
/// renders as a faint zero). Totals are aggregated across the
/// instances in scope, so two mail sources both syncing `inbox` render
/// one chip (map keys are "<instance>\0<folder>").
fn merged_folder_chips(
    source: Option<&str>,
    per_folder: &BTreeMap<String, u64>,
    per_folder_totals: &BTreeMap<String, u64>,
) -> Vec<(String, u64)> {
    let in_scope = |key: &str| -> Option<String> {
        let Some((instance, folder)) = key.split_once('\0') else {
            return None;
        };
        if source.is_some_and(|source| source != instance) {
            return None;
        }
        Some(folder.to_owned())
    };
    let mut merged: BTreeMap<String, u64> = BTreeMap::new();
    for key in per_folder_totals.keys() {
        if let Some(folder) = in_scope(key) {
            merged.entry(folder).or_insert(0);
        }
    }
    for (key, unread) in per_folder {
        if let Some(folder) = in_scope(key) {
            *merged.entry(folder).or_insert(0) += *unread;
        }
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
    // Soft number shortcuts for the first instances.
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
        ))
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

    // Folder navigation appears only when some source reports folders:
    // "All folders" plus each folder with its unread count. Chips come
    // from per-folder totals, so a folder stays on the rail (with a
    // zero badge) even when all its mail is read; counts are keyed
    // "<instance>\0<folder>"; chips merge by folder name across the
    // instances in scope (the selected source, or all instances when
    // "All sources" is picked), matching how the store filters
    // `i.folder` across instances.
    let folder_chips = merged_folder_chips(
        state.source.as_deref(),
        &state.counts.per_folder,
        &state.counts.per_folder_totals,
    );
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

    let content = content
        .spacing(2)
        .padding(Padding {
            top: 14.0,
            right: 10.0,
            bottom: 14.0,
            left: 10.0,
        })
        .width(Length::Fixed(RAIL_WIDTH));

    container(content)
        .width(Length::Fixed(RAIL_WIDTH))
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
    let rows: Vec<Element<'_, Message>> = state
        .rows
        .iter()
        .enumerate()
        .map(|(index, item)| inbox_row(index, item, state.selected == index, t))
        .collect();

    let mut list_rows = rows;
    if state.has_older && !state.searching {
        list_rows.push(
            button(text("Load older ↓").size(12.5).color(t.dim))
                .on_press(Message::LoadOlder)
                .padding([8, 12])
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
        column(list_rows)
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
                 / search · 1–9 sources · r refresh · t theme",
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
    let meta = row![
        text(item.actor.clone()).size(13).font(Font {
            weight: iced::font::Weight::Bold,
            ..Font::DEFAULT
        }),
        text(&item.instance).size(11).color(t.faint),
        text(humanize_age(&item.occurred_at))
            .size(11)
            .color(t.faint),
    ]
    .spacing(8)
    .align_y(Alignment::Center);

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

fn detail_pane(state: &App, t: Tokens, width: f32) -> Element<'_, Message> {
    let thread = state
        .detail
        .clone()
        .or_else(|| state.selected_row().map(|row| vec![row.clone()]))
        .unwrap_or_default();

    if thread.is_empty() {
        return container(space::horizontal().width(Length::Fixed(width)))
            .width(Length::Fixed(width))
            .into();
    }

    let root = &thread[0];
    let kind_label = root.kind.label();

    let mut rows: Vec<Element<'_, Message>> = vec![
        micro_label(format!("{kind_label} · {}", root.instance), t),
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

    // Root body, rendered as markdown (pre-parsed in `reload_detail` so
    // the element borrows UI state, not a local).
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
    rows.push(body_card.into());

    // Thread replies, rendered as markdown like the root (plain-text
    // fallback when the parsed reply is empty).
    for (reply_index, reply_row) in thread.iter().skip(1).enumerate() {
        let reply_md = state.detail_reply_mds.get(reply_index);
        let body: Element<'_, Message> = match reply_md {
            Some(items) if !items.is_empty() => {
                markdown::view(items.iter(), current_theme(state)).map(Message::OpenUrl)
            }
            _ => text(reply_row.body_md.clone()).size(12.5).color(t.ink).into(),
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

    let content = column(rows)
        .spacing(10)
        .padding(Padding {
            top: 16.0,
            right: 16.0,
            bottom: 16.0,
            left: 16.0,
        })
        .width(Length::Fixed(width));

    container(content)
        .width(Length::Fixed(width))
        .height(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
            border: iced::Border {
                color: t.line,
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn status_bar(state: &App, t: Tokens) -> Element<'_, Message> {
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

    let mut bar = row![text(summary).size(12), space::horizontal()].spacing(18);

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

    let bar = bar.spacing(18).align_y(Alignment::Center).padding(Padding {
        top: 9.0,
        right: 18.0,
        bottom: 9.0,
        left: 18.0,
    });

    container(bar)
        .width(Length::Fill)
        .style(move |_theme: &Theme| container::Style {
            background: Some(iced::Background::Color(t.rail)),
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
    use super::{humanize_size, legacy_graph_mail_folders, parse_options_fields, App};
    use crate::{AppService, Store, Supervisor};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    // A minimal App over a hermetic temp-dir database — never
    // `Store::open(None)`, which would hit (and migrate) the developer's
    // live user DB. The TempDir handle is leaked on purpose so the
    // SQLite file outlives the App for the duration of the test.
    fn bare_app() -> App {
        use one_place_core::config::{Config, SourceConfig};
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
        let store = Arc::new(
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
            detail: None,
            searching: false,
            search_input: String::new(),
            search_count: 0,
            source: None,
            kind_filter: None,
            folder_filter: None,
            unread_only: false,
            selected: 0,
            has_older: false,
            detail_open: false,
            detail_slide: super::Animation::new(false),
            detail_md: Vec::new(),
            detail_reply_mds: Vec::new(),
            dark: false,
            reduced_motion: false,
            palette_open: false,
            palette_input: String::new(),
            palette_selected: 0,
            settings_open: false,
            settings_form: super::AddSourceForm::default(),
            pending_auth: None,
            error: None,
        }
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

    #[test]
    fn legacy_graph_mail_folders_come_from_legacy_folder_option() {
        use one_place_core::config::{Config, SourceConfig};
        use one_place_sdk::Cursor;
        fn source(plugin: &str, options: toml::Table) -> SourceConfig {
            SourceConfig {
                plugin: plugin.to_owned(),
                enabled: true,
                options,
            }
        }
        let mut custom = toml::Table::new();
        custom.insert("folder".into(), " archive ".into());
        let mut blank = toml::Table::new();
        blank.insert("folder".into(), "  ".into());
        let mut sources: BTreeMap<String, SourceConfig> = BTreeMap::new();
        // Default: no legacy folder option -> inbox.
        sources.insert(
            "mail-default".into(),
            source("graph-mail", Default::default()),
        );
        // Custom legacy folder (trimmed) wins over the default.
        sources.insert("mail-custom".into(), source("graph-mail", custom));
        // Blank/whitespace-only option falls back to inbox.
        sources.insert("mail-blank".into(), source("graph-mail", blank));
        // Non-graph-mail plugins never participate, folder option or not.
        let mut slack_opts = toml::Table::new();
        slack_opts.insert("folder".into(), "inbox".into());
        sources.insert("slack-acme".into(), source("slack", slack_opts));

        let config = Config {
            sources,
            ..Default::default()
        };
        assert_eq!(
            legacy_graph_mail_folders(&config, &BTreeMap::<String, Cursor>::new()),
            vec![
                ("mail-blank".to_owned(), "inbox".to_owned()),
                ("mail-custom".to_owned(), "archive".to_owned()),
                ("mail-default".to_owned(), "inbox".to_owned()),
            ]
        );
    }

    #[test]
    fn legacy_folders_with_folders_configured_resolve_from_the_cursor() {
        use one_place_core::config::{Config, SourceConfig};
        use one_place_sdk::Cursor;
        fn graph_source(options: toml::Table) -> SourceConfig {
            SourceConfig {
                plugin: "graph-mail".to_owned(),
                enabled: true,
                options,
            }
        }
        fn folders_option(names: &[&str]) -> toml::Table {
            let mut options = toml::Table::new();
            options.insert(
                "folders".into(),
                toml::Value::Array(
                    names
                        .iter()
                        .map(|name| toml::Value::String((*name).to_owned()))
                        .collect(),
                ),
            );
            options
        }
        // `folders` configured, legacy `folder` line dropped.
        let mut sources: BTreeMap<String, SourceConfig> = BTreeMap::new();
        sources.insert(
            "mail-link".into(),
            graph_source(folders_option(&["inbox", "archive"])),
        );
        sources.insert(
            "mail-marker".into(),
            graph_source(folders_option(&["inbox", "archive"])),
        );
        sources.insert(
            "mail-marker-wins".into(),
            graph_source(folders_option(&["inbox"])),
        );
        sources.insert(
            "mail-silent-cursor".into(),
            graph_source(folders_option(&["inbox"])),
        );
        sources.insert(
            "mail-blank-entries".into(),
            graph_source(folders_option(&["  ", ""])),
        );
        let config = Config {
            sources,
            ..Default::default()
        };

        // The legacy top-level delta link's URL names the folder.
        let mut from_link = Cursor::new();
        from_link.set(
            "delta_link",
            "https://graph.microsoft.com/v1.0/me/mailFolders/archive/messages/delta?$deltatoken=old",
        );
        // The `legacy_folder` marker wins over the link URL, even when
        // the link names a different (or unconfigured) folder.
        let mut from_marker = Cursor::new();
        from_marker.set(
            "delta_link",
            "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages/delta?$deltatoken=old",
        );
        from_marker.set("legacy_folder", "archive");
        // A cursor with per-folder links but no legacy marker and no
        // top-level link carries no legacy information.
        let mut silent = Cursor::new();
        silent.set("folders.inbox.delta_link", "https://example/in");

        let cursors: BTreeMap<String, Cursor> = BTreeMap::from([
            ("mail-link".to_owned(), from_link),
            ("mail-marker".to_owned(), from_marker.clone()),
            // Marker alone, without any link, is enough.
            ("mail-marker-wins".to_owned(), {
                let mut cursor = Cursor::new();
                cursor.set("legacy_folder", "archive");
                cursor
            }),
            ("mail-silent-cursor".to_owned(), silent),
        ]);
        // mail-blank-entries has no cursor at all; blank `folders`
        // entries count as no usable folders -> historical inbox.
        assert_eq!(
            legacy_graph_mail_folders(&config, &cursors),
            vec![
                ("mail-blank-entries".to_owned(), "inbox".to_owned()),
                ("mail-link".to_owned(), "archive".to_owned()),
                ("mail-marker".to_owned(), "archive".to_owned()),
                ("mail-marker-wins".to_owned(), "archive".to_owned()),
                // Unknown owner and no cursor: skipped, never inbox.
            ]
        );
    }

    #[test]
    fn legacy_folder_resolution_reads_the_stored_cursor() {
        use one_place_core::config::{Config, SourceConfig};
        use one_place_core::store;
        use one_place_sdk::Cursor;
        // Seed a real temp store cursor the way the supervisor does.
        let dir = tempfile::TempDir::new().expect("temp dir");
        let store = Store::open(Some(&dir.path().join("t.sqlite3"))).expect("open temp store");
        let mut cursor = Cursor::new();
        cursor.set(
            "delta_link",
            "https://graph.microsoft.com/v1.0/me/mailFolders/archive/messages/delta?$deltatoken=old",
        );
        store
            .with_tx(|tx| store::save_cursor(tx, "mail-a", &cursor))
            .expect("seed cursor");
        // And a second instance with no cursor at all.
        let loaded = store
            .load_cursor("mail-a")
            .expect("load cursor")
            .expect("seeded cursor");
        let cursors: BTreeMap<String, Cursor> = BTreeMap::from([("mail-a".to_owned(), loaded)]);
        let mut options = toml::Table::new();
        options.insert(
            "folders".into(),
            toml::Value::Array(vec![
                toml::Value::String("inbox".into()),
                toml::Value::String("archive".into()),
            ]),
        );
        let config = Config {
            sources: BTreeMap::from([
                (
                    "mail-a".to_owned(),
                    SourceConfig {
                        plugin: "graph-mail".to_owned(),
                        enabled: true,
                        options,
                    },
                ),
                (
                    "mail-b".to_owned(),
                    SourceConfig {
                        plugin: "graph-mail".to_owned(),
                        enabled: true,
                        options: toml::Table::new(),
                    },
                ),
            ]),
            ..Default::default()
        };
        // mail-a resolves to archive from the stored cursor; mail-b is
        // a legacy single-folder config without options -> inbox.
        assert_eq!(
            legacy_graph_mail_folders(&config, &cursors),
            vec![
                ("mail-a".to_owned(), "archive".to_owned()),
                ("mail-b".to_owned(), "inbox".to_owned()),
            ]
        );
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
    fn options_fields_reject_garbage() {
        assert!(parse_options_fields("nope").is_err());
        assert!(parse_options_fields("=x").is_err());
        assert!(parse_options_fields("").unwrap().is_empty());
    }

    #[test]
    fn folder_chips_merge_across_instances_by_folder_name() {
        let per_folder = BTreeMap::from([
            ("mail-a\0inbox".to_owned(), 2),
            ("mail-b\0inbox".to_owned(), 3),
            ("mail-b\0sentitems".to_owned(), 1),
            ("malformed-key".to_owned(), 9),
        ]);
        let per_folder_totals = BTreeMap::from([
            ("mail-a\0inbox".to_owned(), 5),
            ("mail-b\0inbox".to_owned(), 7),
            ("mail-b\0sentitems".to_owned(), 4),
            ("malformed-key".to_owned(), 9),
        ]);
        assert_eq!(
            super::merged_folder_chips(None, &per_folder, &per_folder_totals),
            vec![("inbox".to_owned(), 5), ("sentitems".to_owned(), 1)]
        );
        assert_eq!(
            super::merged_folder_chips(Some("mail-a"), &per_folder, &per_folder_totals),
            vec![("inbox".to_owned(), 2)]
        );
        assert!(
            super::merged_folder_chips(Some("other"), &per_folder, &per_folder_totals).is_empty()
        );
    }

    #[test]
    fn folder_chip_survives_fully_read_folder() {
        // "sentitems" has rows but zero unread: the chip stays with a 0
        // badge instead of vanishing from the rail.
        let per_folder = BTreeMap::from([
            ("mail-a\0inbox".to_owned(), 2),
            ("mail-a\0sentitems".to_owned(), 0),
        ]);
        let per_folder_totals = BTreeMap::from([
            ("mail-a\0inbox".to_owned(), 4),
            ("mail-a\0sentitems".to_owned(), 6),
            ("mail-b\0archive".to_owned(), 3),
        ]);
        assert_eq!(
            super::merged_folder_chips(None, &per_folder, &per_folder_totals),
            vec![
                ("archive".to_owned(), 0),
                ("inbox".to_owned(), 2),
                ("sentitems".to_owned(), 0),
            ]
        );
        // Source scoping still applies on totals: only mail-a's folders.
        assert_eq!(
            super::merged_folder_chips(Some("mail-a"), &per_folder, &per_folder_totals),
            vec![("inbox".to_owned(), 2), ("sentitems".to_owned(), 0)]
        );
        // A folder present only in totals (never unread recently)
        // still shows with a zero badge.
        assert_eq!(
            super::merged_folder_chips(Some("mail-b"), &per_folder, &per_folder_totals),
            vec![("archive".to_owned(), 0)]
        );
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
    fn reload_detail_falls_back_to_selected_row_body() {
        let mut app = bare_app();
        let now = chrono::Utc::now();
        app.rows.push(one_place_core::store::ItemRow {
            instance: "mail-a".into(),
            native_id: "m1".into(),
            kind: super::EventKind::Mail,
            actor: "sender@example.com".into(),
            title_md: "Subject".into(),
            body_md: "Hello **world**".into(),
            url: None,
            thread_id: None,
            thread_order: None,
            version: 1,
            source_unread: true,
            attention: false,
            occurred_at: now,
            first_seen_at: now,
            read_below_version: 0,
            dismissed_at: None,
            folder: Some("inbox".into()),
            recipients: Vec::new(),
            attachments: Vec::new(),
        });
        app.detail_open = true;
        app.selected = 0;
        app.reload_detail();
        assert!(
            app.detail.is_none(),
            "row is not in the store, so thread_for comes back empty"
        );
        assert!(
            !app.detail_md.is_empty(),
            "detail body falls back to the selected row's markdown"
        );
        assert!(app.detail_reply_mds.is_empty());
    }

    #[test]
    fn opening_search_clears_folder_filter() {
        let mut app = bare_app();
        app.folder_filter = Some("inbox".into());
        app.kind_filter = Some(super::EventKind::Mail);
        app.selected = 4;
        let _ = super::update(&mut app, super::Message::ToggleSearch);
        assert!(app.searching);
        assert_eq!(app.folder_filter, None, "search ignores folders");
        assert_eq!(app.selected, 0);
        assert!(
            app.page_query().folder.is_none(),
            "page query no longer carries the folder scope"
        );
    }
}
