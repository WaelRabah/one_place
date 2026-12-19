# ADR 0003: GitHub plugin — notifications mirror with etag polling

**Status:** Accepted

**Date:** 2026-12-19

## Context

The plan (step 9) chose GitHub as the first real provider: a read-only
notifications inbox. The GitHub Notifications API offers
`GET /notifications` (list of notification *threads*, paged, newest
first), `PUT /notifications` (mark read — v1 does not use it), and
conditional requests via `ETag`/`If-None-Match` returning `304`.

## Decision

1. **Scope = unread-thread mirror.** The plugin lists notifications
   with `all=true` (`unread` and read threads alike) so a thread read
   at GitHub arrives here with `source_unread: false`; the ingestor's
   flip path advances the local read cutoff instead of the item
   vanishing. Threads no longer listed (dismissed at GitHub or pruned)
   are never tombstoned by polls — only the initial snapshot reconciles,
   against the most recent window (≤10 pages × page size).
2. **Runs are snapshots, polls are incremental.** The first run after a
   task start stages pages under a fresh snapshot UUID and reconciles
   at `SnapshotDone`; steady-state polls and user refreshes emit
   incremental batches only. A `304` short-circuits the sync entirely —
   in particular, a restart whose etag still matches sends no batches
   and its `SnapshotDone` is safely ignored by the abandoned-snapshot
   guard in the ingestor.
3. **Auth = pasted PAT, keychain-stored.** No OAuth dance in v1: the
   plugin prompts once with `AuthPrompt::PasteSecret` (classic PAT with
   `repo` or `notifications` scope; fine-grained works with the
   Notifications read permission) and keeps it under
   `service "one-place", account "<instance>:token"`. A `401/403`
   surfaces as `PluginError::Auth` → `NeedsAuth` in the rail.
4. **Poll cadence: 60s default, 30s floor** (`poll_secs` option),
   honoring GitHub's conditioning guidance. `429` maps to
   `PluginError::RateLimit` with `Retry-After`, and the supervisor's
   backoff honors it.
5. **Self-hosted support via `base_url`** (`https://ghe.example.com`),
   where the plugin targets `<base>/api/v3/notifications`.
6. **Mapping.** `reason ∈ {mention, team_mention, review_requested,
   assign, invitation}` → `attention` ("needs you"). Kind:
   `mention/team_mention → Mention`, `ci_activity` or `CheckSuite → Ci`,
   `PullRequest → Review`, everything else `Message`. The subject's API
   URL is rebased into a browsable html URL (pulls→pull, commits→commit,
   issues/releases kept).

## Consequences

- The inbox reflects the most-recent window of GitHub threads; flags,
  not presence, carry read state. Deep history lives at GitHub.
- A PAT copy sits in the OS keychain; revoking it at GitHub moves the
  source to needs-login.
- CI failure *details* (logs, failing job) are not in the notification
  payload; enrichment, if wanted, is a later config-gated fetch.
- GitLab (step 11) follows this shape: same contract, same polling
  posture, different endpoints.

## Rejected alternatives

- **`all=false` + PUT nothing**: unread-only listing makes provider-read
  items disappear silently and provides no flip signal — worse triage
  semantics for the same cost.
- **OAuth device flow now**: more moving parts (client id secret, device
  codes) for the same token the user can paste; revisit if tokens rotate.
- **Per-thread fetches for actor/subject detail**: one API call per
  item per sync; the notification payload is good enough for triage.
