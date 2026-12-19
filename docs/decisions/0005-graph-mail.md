# ADR 0005: Graph mail via OAuth device-code flow and folder-scoped deltas

**Status:** Accepted (plan steps 14–15)
**Context:** DESIGN.md §7 selects Microsoft Graph (`/me/messages`,
delta queries, OAuth) for mail, and ADR 0000 (design amendments)
restricts v1 to Microsoft-only mail with a read-only posture. One
.prerequisite lives outside the code: an **Azure app registration**
(tenant id + client id, "public client / allow public client flows") —
without it the plugin cannot be exercised against a live tenant; all
tests run against a fake Graph.

## Decision

1. **Device-code flow for login.** A desktop app has no web origin
   worth registering; the device-code flow needs only `client_id` and
   gives the user a code + URL via `AuthPrompt::DeviceCode`. The
   refresh token lands in the OS keychain (`refresh_token`) and
   renews silently on every start; `invalid_grant` re-runs the
   interactive flow automatically after a supervisor restart.
   Scopes: `offline_access Mail.Read` (read-only).
   *Rejected:* authorization-code + loopback redirect — Microsoft
   adds loopback URIs to the app registration per user machine, and
   the loopback plumbing already exists but buys nothing here;
   client-secret flows — impossible for a public desktop client and
   wrong posture for a local app.
2. **Folder-scoped mirror.** We sync
   `/me/mailFolders/{folder}/messages` (default `inbox`) rather than
   `/me/messages`: whole-mailbox deltas would flood the inbox with
   Sent Items and Drafts. The folder is configurable for people who
   triage a subfolder.
3. **Deltas anchored by `$deltaToken=latest`.** The first snapshot
   pages recent history (ordered, bounded by `max_backfill`, staged
   under one snapshot id), then requests a delta link anchored at
   "now" — the snapshot *is* the current state, so the first sweep
   only sees changes. Sweeps follow `@odata.nextLink`; `@removed`
   entries become explicit `ItemKey` removals; the new
   `@odata.deltaLink` commits with the final batch, so a crash
   mid-sweep replays idempotently (the ingestor's versioning
   dedupes).
4. **Read state mirrors the provider, reading stays local.**
   `isRead: false` arrives unread; we never PATCH back (read-only
   v1). "High importance" maps to `attention`.
5. **Conversation threading.** Items share `conversationId` as
   `thread_id`, so a mail thread renders as one thread in the UI,
   ordered by `receivedDateTime`.
6. **Token handling.** Access tokens live in run memory only; the
   keychain holds just the refresh token. Access expiry refreshes
   proactively (120 s slack) and reactively (one retry on 401)
   before surfacing an auth error.
7. **HTML mail bodies convert to Markdown in the plugin** (step 15),
   upholding the SDK rule that no web markup crosses the plugin
   boundary. Graph wire types use `#[serde(rename_all = "camelCase")]`
   with `receivedDateTime` required — a wire mismatch must fail
   loudly, not silently default.

## Consequences

- The SDK cursor doc's `graph-mail` shape (`delta_link`, optionally
  `next_link`) is realized as just `delta_link`; sweeps are atomic
  enough not to need a persisted `next_link`.
- Tests fake both the identity endpoint and Graph on one localhost
  server (routes don't collide); the fake returns spec-shaped
  snake_case OAuth responses and Graph-shaped camelCase resources,
  which is what caught the silent-default hazard in (7).
