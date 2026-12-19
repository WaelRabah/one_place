# ADR 0000 — Design amendments and §9 answers

Status: Accepted (plan revision 3, approved).

This record amends [`DESIGN.md`](../../DESIGN.md) where the reviewed plan
changed the design, and answers the four open questions in `DESIGN.md` §9
(lines 280–289) explicitly rather than by silent assumption.

## Answers to DESIGN.md §9

1. **Framework — Iced, pending the step-2 spike gate.**
   The app is built with Iced 0.14 (pinned exactly: `iced = "=0.14.0"`).
   Step 2 renders a static three-pane spike from `mock.html` and records a
   decisive verdict in `docs/decisions/0001-ui-framework.md`. If the spike
   fails the visual / scrolling / accessibility bar, the fallback is Tauri 2 —
   and because `one-place-core` and every plugin are Iced-free, that fallback
   touches only `crates/app`. The rejected alternative (Tauri-first) reaches
   polished visuals faster but violates the native-Rust goal in `DESIGN.md` §2
   and puts the UI in a browser engine.

2. **First plugins — GitHub first.**
   GitHub notifications (step 9) prove the pipeline with the simplest
   OAuth/REST story; GitLab (step 11) then proves the GitLab ↔ GitHub swap.
   Slack follows (steps 12–13) and Microsoft Graph mail last (steps 14–15),
   so the app is useful before Slack's workspace-approval dependency lands.

3. **Write actions — read-only v1.**
   No sending/replying/commenting from inside One Place. Items carry validated
   `https` deep links ("open in source"). Write actions are an explicit
   out-of-scope item for v1 (see plan "Out of scope").

4. **Mail provider — Microsoft Graph only.**
   Outlook/Microsoft 365 via Microsoft Graph (`/me/messages`, delta queries,
   delegated `Mail.Read`). IMAP and non-Microsoft accounts are out of scope
   for v1; the plugin boundary leaves room for a future IMAP plugin without
   core changes.

## Amended crate layout (supersedes DESIGN.md §5 lines 155–168)

`DESIGN.md` put the `Plugin` trait and normalized types inside
`one-place-core`. The reviewed plan instead introduces a dedicated contract
crate, because with the trait in core, core would have to depend on every
plugin crate for its registry and every plugin would depend on the host —
a cycle. The amended layout:

| Crate | Responsibility |
|---|---|
| `one-place-sdk` | The contract: `SourcePlugin::run(ctx, control, out)`, `Item`/`Body`, `SyncBatch` (500-item cap, fresh-UUID `snapshot_id`), `AuthPrompt`, `Cursor`, `ScopedSecretStore`. Depends on neither host nor plugins. |
| `one-place-core` | UI-agnostic host: config, supervisor + `AuthCoordinator`, ingestor (sole writer of `item.version`), SQLite read model, triage overlay, `AppService`. |
| `one-place` (app) | Iced composition root: three-pane UI, palette, settings. All Iced code lives here. |
| `one-place-mock` | Built-in demo plugin (scripted snapshot + timer items), compiled only behind `--features demo-sources`. |
| `one-place-github` / `one-place-gitlab` / `one-place-slack` / `one-place-graph-mail` | One crate per provider, each implementing `SourcePlugin`. |

Rules that follow from the split:

- `version` does not exist on the SDK wire type. It is a column in the SQLite
  read model, assigned solely by the ingestor inside each batch transaction.
- Plugins never depend on core; core depends on the SDK and, for its registry,
  on each plugin crate.
- Any source instance can be enabled, disabled, or swapped (e.g. GitLab →
  GitHub) from configuration without an app restart; the supervisor starts and
  stops one Tokio task per instance.

## Mock plugin packaging (plan open question 4)

Recommended and adopted: the mock plugin is compiled into the app only behind
`--features demo-sources`, so testing the UI never needs live credentials and
release binaries never ship synthetic data.
