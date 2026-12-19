# One Place — Design Document

> One window for all your work communication. No more context switching.

One Place is a desktop application that brings your chat, email, and code-review
notifications together into a single, calm surface. It is built in Rust with a
modular, plugin-based architecture: every external service (Slack, Outlook mail,
GitLab, GitHub, …) is an independent plugin that can be enabled, disabled, or
replaced without touching the core application.

Status: **approved plan (revision 3)** — implementation in progress. Decisions
and amendments (including the `one-place-sdk` contract crate) are recorded in
[`docs/decisions/`](./docs/decisions/).

---

## 1. The problem

During a normal workday you rotate between:

- **Chat** (Slack) — channels, DMs, threads, mentions
- **Email** (Outlook) — inbox, replies, calendar invites
- **Code** (GitLab or GitHub) — MRs/PRs, reviews requested, CI failures, issues

Each lives in a different app, with a different notification model, different
search, and different keyboard shortcuts. The cost isn't the tools themselves —
it's the constant context switching between them.

**One Place's promise:** open it in the morning, glance at one feed, and know
everything that needs your attention — then act on it without leaving the app.

## 2. Goals & non-goals

**Goals**

- One unified inbox: chat messages, emails, and code-review notifications in a
  single chronological, filterable stream.
- Modular plugins: enable/disable each integration in config; swap GitLab ↔
  GitHub by flipping a setting, not by rewriting code.
- A minimal, fluid, beautiful interface (2026 design language): calm, spacious,
  fast, keyboard-first.
- Native Rust desktop app: fast startup, low idle memory, no webview.

**Non-goals (v1)**

- Sending messages / replying inside third-party tools (read + triage first;
  "open in source" deep links for now — write actions come later per plugin).
- Mobile apps.
- Third-party plugin marketplace / Wasm sandboxing (the architecture leaves
  room for it; see §6.4).

## 3. Technology choice: UI framework

We evaluated the serious Rust GUI options available in 2026.

| Framework      | Paradigm                          | Verdict for One Place |
|----------------|-----------------------------------|-----------------------|
| **Iced**       | Retained-mode, Elm architecture   | ✅ **Chosen.** Rich built-in widgets (scrollables, grids, pickers), animation support, MIT licensed. Best fit for a long-lived, animated, multi-pane surface. |
| egui           | Immediate mode                    | Fast to prototype, but reads as a developer tool; repaints entire UI every frame — poor fit for an always-on inbox you stare at all day. |
| Slint          | Declarative `.slint` markup       | Polished and stable (1.x), but adds a second language to learn and has a royalty-free/GPL/commercial licensing split to navigate. |
| Tauri 2        | Webview + Rust backend            | Instant access to HTML/CSS, but it's a web UI inside a browser engine — conflicts with "native Rust app" goal, heavier footprint. |
| Dioxus / GPUI  | React-like / Zed's UI layer       | Dioxus is webview-first today; GPUI is pre-1.0 with little documentation outside Zed. |

**Decision: Iced.** Its retained widget tree and built-in animation primitives
are exactly what a fluid, dynamic interface needs (smooth pane transitions,
animated unread indicators, sliding detail panel). The Elm-style
`state → update → view` loop also makes the app's behavior predictable and
testable.

Known costs, accepted deliberately:

- iced is pre-1.0 (0.x): expect occasional breaking changes between minor
  releases. Mitigation: pin the version, and keep all UI code in the
  `one-place` app crate so the plugin/core layers never depend on iced.
- Longer compile times than egui. Mitigation: workspace layout keeps unrelated
  crates from recompiling together.

## 4. UI concept

### 4.1 Layout

```
┌────────────────────────────────────────────────────────────────┐
│  One Place                                        ⌘K ⌕ settings│
├──────────┬──────────────────────────────────┬──────────────────┤
│ Sources  │  Inbox                           │  Detail          │
│          │                                  │                  │
│ ○ Slack  │  ● Sarah mentioned you in #eng   │  #eng — thread   │
│ ○ Mail   │    "can you check the MR?"       │                  │
│ ○ GitLab │  ○ MR !482 ready for review      │  body…           │
│          │  ○ CI failed on main             │                  │
│          │                                  │  [Open in GitLab]│
├──────────┴──────────────────────────────────┴──────────────────┤
│ 4 unread · 2 mentions · 1 review requested      ● connected    │
└────────────────────────────────────────────────────────────────┘
```

- **Left rail — Sources:** one row per enabled plugin with its unread count.
  Clicking filters the inbox to that source; "All" shows everything.
- **Center — Inbox:** the unified, chronological feed. Every item is a
  normalized card: source icon, actor, title, snippet, time. Unread items are
  visually distinct; mentions and review-requests get a subtle accent.
- **Right — Detail:** selecting an item slides in its full content (message
  thread, email body, MR description + CI status) with a deep link to open it
  in the original tool.
- **Status bar:** aggregate counts + connection health per plugin.

### 4.2 Interactions

- **Keyboard-first:** `⌘K` command palette (jump to any item/source, run
  actions), `↑/↓` moves through the inbox, `Enter` opens detail, `Esc` closes,
  number keys `1–9` switch source filters. Mouse support everywhere, keyboard
  support *first*.
- **Filters:** by source (rail), by kind (mention / review / CI / mail), and a
  text search over the normalized stream.
- **Fluid motion:** pane transitions, detail-panel slide, unread-dot pulses —
  all animated through iced's animation support; motion is purposeful, never
  decorative noise, and respects reduced-motion settings.
- **Mark read** on open, **snooze** (coming post-v1), and an "Open in source"
  deep link per item.

### 4.3 Visual language (2026, minimal)

- **Calm neutrals, one accent.** Warm off-white / soft charcoal surfaces,
  generous whitespace, small caps micro-labels, a single accent color reserved
  for "needs your attention" (mentions, review requests).
- **Typography:** a humanist sans for UI text (e.g. Inter or system font),
  tabular numerals for counts/timestamps, tight tracking on headings.
- **Dark mode from day one**, following the OS theme; both themes hand-tuned,
  not inverted.
- **No chrome:** flat surfaces separated by hairlines, soft shadows only on
  floating elements (command palette, detail panel). The UI should feel like
  paper, not plastic.

## 5. Architecture overview

```
┌──────────────────────────────────────────────────────────────┐
│  one-place  (app crate — iced GUI)                            │
│  unified inbox · detail pane · command palette · settings UI  │
└───────────────▲──────────────────────▲───────────────────────┘
                │  normalized events   │  plugin actions
┌───────────────┴──────────────────────┴───────────────────────┐
│  one-place-core                                               │
│  Plugin trait · Event model · config · keychain secrets       │
│  plugin registry · event bus · dedup/read-state store (sqlite)│
└───▲─────────────▲─────────────▲─────────────▲────────────────┘
    │             │             │             │
┌───┴────┐  ┌─────┴────┐  ┌─────┴─────┐  ┌────┴──────┐
│ slack  │  │ outlook/ │  │  gitlab   │  │  github   │
│ plugin │  │  mail    │  │  plugin   │  │  plugin   │
└────────┘  └──────────┘  └───────────┘  └───────────┘
   (each plugin is its own crate implementing the Plugin trait)
```

Workspace crates:

| Crate              | Responsibility |
|--------------------|----------------|
| `one-place`        | The iced application: window, layout, interaction, rendering. |
| `one-place-core`   | Plugin trait, normalized event types, config loading, secrets, registry, event bus, persistence. No UI dependencies. |
| `one-place-slack`  | Slack plugin (Socket Mode / Web API). |
| `one-place-mail`   | Outlook/Graph mail plugin (IMAP fallback). |
| `one-place-gitlab` | GitLab plugin (REST + webhooks/polling). |
| `one-place-github` | GitHub plugin (REST + webhooks/polling). |

The core knows *nothing* about iced, and plugins know nothing about the UI.
That separation is what keeps the framework choice reversible and the plugins
independently testable.

## 6. Plugin architecture

### 6.1 The Plugin trait

Every integration implements one trait. The core talks to plugins only through
it — this boundary is the whole extensibility story.

```rust
#[async_trait]
pub trait Plugin: Send + Sync {
    /// Static identity: id, display name, icon, kind.
    fn manifest(&self) -> &Manifest;

    /// Connect using secrets from the keychain (OAuth token / API token).
    async fn connect(&self, credentials: Credentials) -> Result<(), PluginError>;

    /// Stream normalized events as they arrive.
    fn events(&self) -> impl Stream<Item = Event>;

    /// Disconnect and release resources.
    async fn disconnect(&self) -> Result<(), PluginError>;
}
```

Plugins run as trait objects behind the registry; the core constructs only the
plugins enabled in config, each on its own async task, feeding one shared
event bus.

### 6.2 Normalized event model

All plugins translate their native payloads into **one shared shape**. The UI
never sees Slack's JSON or GitLab's JSON — only this:

```rust
pub struct Event {
    pub id: EventId,                 // "<plugin>:<native-id>", globally unique
    pub source: SourceId,            // "slack" | "mail" | "gitlab" | "github"
    pub kind: EventKind,             // Message | Mention | Email | ReviewRequested
                                     // | ReviewComment | CiFailed | CiPassed
                                     // | IssueAssigned | CalendarInvite | …
    pub actor: Option<String>,       // who/what triggered it
    pub title: String,               // short headline
    pub body: Option<String>,        // snippet / full text for detail pane
    pub url: Option<String>,         // deep link into the source tool
    pub thread_id: Option<String>,   // group replies (email threads, MRs)
    pub occurred_at: DateTime<Utc>,
    pub read: bool,
    pub requires_attention: bool,    // mentions, review requests
}
```

Because every provider emits the same `EventKind` vocabulary, the inbox,
filters, counts, and search work identically regardless of which plugins are
on — and **GitLab ↔ GitHub is a config flip**: both emit `ReviewRequested`,
`CiFailed`, `IssueAssigned`, etc.

### 6.3 Configuration & secrets

- **Config:** `~/.config/one-place/config.toml` — which plugins are enabled,
  provider choice (e.g. `code_hosting = "gitlab"`), refresh intervals, theme.
- **Secrets:** OAuth/API tokens live in the **OS keychain** (via the `keyring`
  crate), never in the config file. Plugins receive credentials at connect
  time and don't persist them.
- **Auth flows:** OAuth where the provider supports it (GitHub, GitLab,
  Slack, Microsoft Graph); personal access tokens as a fallback everywhere.

### 6.4 Plugin lifecycle & future-proofing

1. Core reads config → constructs enabled plugins → each `connect()`s and
   streams `Event`s into the bus.
2. Core deduplicates by `EventId`, tracks read state in SQLite, and pushes
   new events to the UI.
3. Toggling a plugin in settings restarts just that plugin — no app restart.

**Deliberately not in v1:** Wasm-isolated third-party plugins. The trait
boundary is designed so a future host can run plugins out-of-process
(wasmtime) behind the same interface without changing the core or UI.
In-process trait objects keep v1 simple and fast; separate processes were
rejected as over-engineering for a single-user desktop app.

## 7. Data flow (end to end)

```
Slack Socket Mode ─┐
Graph /mailFolders ┤
GitLab REST poll   ├─► Plugin ─► normalized Event ─► bus ─► dedup + sqlite
GitHub REST poll   ┘                                                      │
                                                                          ▼
                              UI renders inbox ◄── read state / filters
```

- **Slack:** Socket Mode websocket for real-time messages/mentions.
- **Mail (Outlook/Microsoft 365):** Microsoft Graph (`/me/messages`, delta
  queries) with OAuth; IMAP as a generic fallback for non-Microsoft accounts.
- **GitLab / GitHub:** REST polling + conditional requests (ETags) on a short
  interval; webhooks only if exposed (desktop has no public endpoint, so
  polling is the honest default).

## 8. Suggested build order (after design approval)

1. **Skeleton:** workspace crates, config + keychain plumbing, empty iced
   window with the three-pane layout.
2. **Core event pipeline:** bus, SQLite store, dedup, read state — with a
   built-in **mock/demo plugin** emitting synthetic events so the UI is fully
   exercisable before any real integration exists.
3. **First real plugin:** GitHub (simplest OAuth/REST story) → then GitLab
   (proves the code-hosting swap), Slack, mail.
4. **Polish:** command palette, search, animations, themes, settings screen
   for plugin enable/disable.

## 9. Open questions for you

> **Resolved** by [`docs/decisions/0000-design-amendments.md`](./docs/decisions/0000-design-amendments.md)
> (plan revision 3, approved): Iced pending the step-2 spike gate, GitHub-first,
> read-only v1, Microsoft Graph only. The ADR also records the amended crate
> layout with a dedicated `one-place-sdk` contract crate (superseding §5).
> Original questions kept below for context.

1. **Framework:** Iced (recommended, native) vs. Tauri 2 (web UI, fastest path
   to fancy visuals)? — my recommendation is Iced.
2. **First plugins:** GitHub-first or Slack-first? (Remote work = Slack is
   daily-driver; GitHub is technically simplest.)
3. **Write actions:** read-only v1 with "open in source" links, or reply/
   comment actions from day one? (My recommendation: read-only v1.)
4. **Mail provider:** Microsoft 365 / Outlook specifically, or generic IMAP
   too?

---

*Research basis (2026): Pi Stack and Rust Studio framework comparisons —
egui for quick tools, Iced for polished animated desktop apps, Slint for
designer collaboration/embedded, Tauri 2 for web UIs. Full citations in the
chat thread where this design was presented.*
