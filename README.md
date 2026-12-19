# One Place

One window for all your work communication. One Place unifies the
things that need your attention — Slack messages, Outlook mail, GitHub
and GitLab notifications — into a single, calm, keyboard-first inbox.

Built in Rust with a native [Iced](https://iced.rs) UI: minimal,
fluid, and fast on a laptop battery.

```
Slack (Socket Mode + Web API)  ─┐
Outlook (Microsoft Graph)       ├─► plugin ─► normalized item ─► SQLite read model ─► Iced UI
GitLab todos                    │                                        (FTS5 search)
GitHub notifications + CI       ─┘
```

## What it does

- **One triage inbox** — every source lands as the same shape: actor,
  title, body, thread, deep link, "needs you" flag. Mentions, review
  requests, CI failures, mail, chat — filtered in the rail, triaged
  with the keyboard.
- **Real plugins, not push feeds** — each provider syncs on its own
  cadence with proper cursors (watermarks, delta links, ETags), a
  full backfill on first run, and live updates where the provider
  offers them (Slack Socket Mode).
- **Read state is yours** — read/dismiss lives locally in SQLite;
  sources are read-only. Reading a message here never calls the
  provider's API.
- **Swap sources without restarting** — enable, disable, add or
  remove a source in Settings; its plugin task starts or stops
  live, and history survives.
- **Search everything** — `/` opens full-text search across every
  title and body (SQLite FTS5).
- **Secrets stay in the OS keychain** — tokens never touch
  `config.toml` or the database.

## Install

### With curl (macOS)

**One command** — resolves the latest release on GitHub, checks
its SHA-256, mounts the DMG and drops `One Place.app` into
`/Applications`:

```sh
curl -fsSL https://raw.githubusercontent.com/WaelRabah/one_place/main/install.sh | sh
```

The repository is currently **private**, so both the script and its
GitHub API calls need a token — the `gh` CLI's works for both
(harmless once the repo goes public):

```sh
curl -fsSL -H "Authorization: Bearer $(gh auth token)" \
  https://raw.githubusercontent.com/WaelRabah/one_place/main/install.sh \
  | GH_TOKEN="$(gh auth token)" sh
```

Pin a version with `ONE_PLACE_VERSION=v0.1.0`, or install somewhere
else with `ONE_PLACE_DEST=~/Applications`. The DMG also carries an
`/Applications` alias, so drag-installing from Finder works too.

Releases are built by CI. **Every commit to `main` publishes a new
rolling release** (`v0.1.<run number>`), and pushing a `v*` tag
publishes a stable release (use `0.2.x` and up — the `0.1.x` line is
reserved for rolling builds). Either way CI builds the release binary
on a macOS runner, packages it as a compressed DMG
(`scripts/make-dmg.sh` — see `docs/decisions/0006`) and publishes a
GitHub Release with the DMG and a `SHASUMS256.txt`. The one-liner
above always installs the newest release; pin with
`ONE_PLACE_VERSION=v0.2.0` for a specific one.

### From source

Requires Rust stable (rustup) and, on Linux, `libdbus-1-dev`
(keychain) plus Iced's system libraries.

```sh
cargo run --release
```

On first run the app seeds a **demo source** (the built-in mock
plugin) so the full experience opens immediately. Swap it for real
sources in Settings (`⌘,`) or by editing the config file at
`~/Library/Application Support/one-place/config.toml` (macOS) or
`~/.config/one-place/config.toml` (Linux).

## Configuring sources

`config.example.toml` documents every plugin. The short version:

```toml
[sources.github-work]
plugin = "github"                  # prompts for a personal access token

[sources.gitlab-work]
plugin = "gitlab"
base_url = "https://gitlab.example.com"   # self-hosted; prompts for a PAT

[sources.slack-acme]
plugin = "slack"
socket_mode = true                 # live delivery; needs an app-level token

[sources.work-mail]
plugin = "graph-mail"
tenant_id = "…"                    # Azure app registration
client_id = "…"
```

Every login (PAT paste, Slack tokens, Microsoft device-code) surfaces
in the app as a modal; the resulting tokens/refresh tokens are stored
in the OS keychain under service `one-place`.

> **Graph mail prerequisite:** the mail plugin needs an Azure app
> registration (single-tenant or multi-tenant, *allow public client
> flows*, delegated `Mail.Read`). Its `tenant_id` and `client_id` go
> in the config; no client secret is used.

## Keyboard

| Key | Action |
| --- | --- |
| `⌘K` | command palette |
| `/` | full-text search |
| `↑` `↓`, `Enter`, `Esc` | navigate, open thread, close |
| `u` | unread only |
| `d` | dismiss item |
| `1`–`9` | jump to source |
| `r` | refresh all sources |
| `t` | toggle theme |
| `⌘,` | settings |

## Architecture

```
crates/
  sdk         the plugin contract: items, control channel, auth, cursors, secrets
  core        host: SQLite read model + FTS5, ingestor, supervisor, AppService
  app         the Iced composition root (the only crate that knows both)
  github      notifications mirror (+ optional CI enrichment), ETag polling
  gitlab      todos inbox
  slack       Web API backfill + Socket Mode live layer
  graph-mail  Microsoft Graph: device-code OAuth, delta sync, HTML→Markdown
  mock        demo plugin
```

Design and decisions live in [`DESIGN.md`](./DESIGN.md) and
[`docs/decisions/`](./docs/decisions/) (ADRs 0000–0005). The plugin
boundary is designed so a future host can run plugins out-of-process
behind the same interface.

## Development

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -- -D warnings
cargo test --workspace
```

Integration tests run every plugin against a fake local provider
(Slack Web API, Slack Socket Mode envelopes, Graph + Azure AD) — no
network, no real accounts. CI runs the same matrix on macOS and
Linux.

## License

MIT
