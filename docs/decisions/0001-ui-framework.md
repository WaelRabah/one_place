# ADR 0001: UI framework — Iced (spike verdict)

**Status:** Accepted

**Date:** 2026-12-19

**Supersedes:** the "Iced pending step-2 spike" placeholder in
[ADR 0000](./0000-design-amendments.md) question 1.

## Context

ADR 0000 recorded Iced 0.14 as the presumptive UI framework, gated on a
step-2 spike: render a static three-pane from `mock.html` (grid proportions
`190px | 1fr | 320px`, warm-neutral palette with `#c2410c` accent reserved
for needs-attention), a light/dark toggle, a scrollable inbox with keyboard
navigation (`↑`/`↓` select, `Enter` open detail, `Esc` close), and at least
one slide-in animation with a reduced-motion off-switch. Tauri 2 was the
documented fallback if the spike failed the visual/scrolling bar.

## What the spike built

`crates/app/src/main.rs` + `crates/app/src/theme.rs` (committed on top of
step 1):

- Three-pane layout, fixed `190px` rail / flexible inbox / `320px` detail,
  matching `mock.html` proportions, in a 1120×720 window.
- A `Tokens` palette struct with day and night variants derived from the
  mock's CSS variables (`--bg #f4f2ee`, `--panel #fdfcf9`, `--accent
  #c2410c`, …), applied via Iced `Theme::custom` + per-widget `style`
  closures. One accent rule preserved: the unread dot uses the accent only
  for attention ("needs you") items, dim otherwise.
- Scrollable inbox list with `↑`/`↓` selection movement, `Enter` opens the
  detail pane, `Esc` closes it, key handling routed through an Iced
  subscription (with `⌘`-aware `command` flag captured for future use).
- Detail-pane slide-in implemented with `iced::animation::Animation<bool>`
  (220ms, ease-out-cubic) projecting a 0.0–1.0 progress onto pane width;
  a `m`-key reduced-motion toggle snaps the animation to its end state.
- Light/dark theme toggle.

## Findings

- Iced 0.14 exposes everything the spike needed: `animation::Animation`
  with easing, `keyboard::Key::Named` matching, custom `Theme` palettes,
  per-widget style closures, `Rule`/`Container` styling sufficient to
  reproduce the mock's calm visual language without a webview.
- The Elm-style `update`/`view` split kept the keyboard model testable as
  pure state transitions (`move_selection`, `set_detail`).
- Cost observed: rustc-level churn in matching Iced 0.14's exact API shape
  (`Alignment::Start`, `rule::Style { fill_mode, snap }`, `Animation<bool>`
  vs `Animation<f32>`) — annoyances, not blockers, and all inside
  `crates/app` by construction.

## Decision

**Use Iced (already the workspace app crate's only UI dependency).** The
spike met the bar: panes, palette fidelity, keyboard nav, and animation
with a reduced-motion off-switch all work natively. Tauri 2 fallback is
dismissed; steps 8+ build the real UI directly in `crates/app` on Iced
0.14.

## Consequences

- All UI code stays in `crates/app`; core and plugin crates remain
  Iced-free, so a hypothetical future framework swap is still localized.
- We pin `iced = "0.14"` and accept minor-version upgrade churn.
- Reduced motion remains a first-class toggle carried into the real
  settings model (step 16).
