# ADR 0002: Slack plugin — Web API backfill, watermarks, identity cache

**Status:** Accepted

**Date:** 2026-12-19

## Context

Slack is the daily-driver chat (the plan's review notes chose a **user
token** scope with a persisted-timestamp Web API backfill, explicitly
deferring real-time push to a later step). The Web API carries
conversation lists, per-channel history, thread replies, and user
profiles — but no per-message read state.

## Decision

1. **Token = pasted user token (`xoxp-…`, `read` scope), keychain-stored.**
   `auth.test` validates it and yields our own user id (mention
   detection) and team url (message deep links).
2. **Backfill arrives read; deltas arrive unread.** Slack has no
   provider-side unread flag. The initial snapshot fetches each
   non-archived conversation's recent history (DM/MPIM first, then up to
   `max_channels` channels) with items landing *read* — history older
   than the sync moment is, by definition, seen. Deltas fetched after the
   watermark land *unread*, and reading happens locally (the local
   `triage` overlay). Mention and DM delta items also set `attention`.
3. **Watermark = newest ts actually fetched per channel** (not wall
   clock): `cursor.channels.<id>.latest` uses the newest backfilled
   message so nothing that landed between the last item and the sync
   moment can be skipped. Deltas pass `oldest=<watermark>` (Slack's
   exclusive bound) and advance the watermark to the newest ts seen.
4. **Threads**: parents with `reply_count > 0` are expanded via
   `conversations.replies` in both backfill and delta paths;
   `thread_id = "<channel>:<thread_ts>"` groups replies in the UI.
5. **Identity cache**: `users.list` → `{id → display name}` map,
   persisted in the cursor under `users` so restarts don't refetch
   (bounded by `max_users`, default 1000; the store rejects oversized
   cursors loudly). Display name preferred, real name fallback, bots
   suffixed.
6. **Polling**: `poll_secs` default 60 (floor 20), paginating every list
   endpoint via `response_metadata.next_cursor`. Slack's JSON-level
   `ok:false` errors (HTTP 200) map to Auth/Transport; 429 maps to
   RateLimit.
7. Socket Mode (live events over WebSocket) is **not** in this step; it
   lands in step 13 behind an option, reusing this file's state.

## Consequences

- The first sync is O(channels × history) requests; capped by
  `max_channels`/`HISTORY_PAGE` and only run once.
- Read state is local-only: reading at Slack does not clear items here
  (nothing to observe), which matches the triage-first v1.
- Message rewrite history is not tracked (edits bump the item version
  via content diff only when text changes).

## Rejected alternatives

- **RTM / Events API first**: real-time requires a public app + OAuth
  dance; the reviewed plan ordered the backfill first and pushes live
  updates to step 13.
- **Wall-clock watermark**: strictly worse than newest-seen — messages
  between the last item and "now" would be skipped.
- **webapi users.info per message**: N+1 requests; the cached list is
  cheaper and usually enough.
