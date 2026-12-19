# ADR 0004: Slack Socket Mode rides the Web API watermarks

**Status:** Accepted (step 13)
**Context:** [ADR 0002](./0002-slack-backfill.md) ships Slack as a Web API
poll (per-channel watermarks, backfill snapshot). DESIGN.md §7 calls for
Socket Mode — a websocket — as the live delivery path for messages and
mentions. This ADR records how the two layers coexist.

## Decision

1. **Opt-in, two tokens.** `socket_mode = true` in the instance options
   enables it; it requires a second secret, the **app-level token**
   (`xapp-…`, scope `connections:write`), stored in the keychain under
   `app_token` — separate from the user token (`xoxp-…`) the Web API
   path uses. A plugin instance therefore prompts at most twice, each
   once.
2. **One watermark world.** Socket events map through the same
   `map_message` as poll results and advance the *same* per-channel
   watermarks (`channels.<id>.latest`). Anything with `ts <= watermark`
   is dropped as a duplicate; watermarks commit with each socket batch.
   Consequence: the poll and the socket are interchangeable producers —
   either can be first, never both.
3. **The poll stays, slower.** The Web API poll continues as the
   catch-up safety net at `3 × poll_secs` (clamped to 60–900 s): a
   dropped socket must never lose a message, and edits
   (`message_changed`) only re-sync through `conversations.history`.
4. **Ack everything, fast.** Every envelope — including `hello` and
   non-event frames — is acked with `{"envelope_id": …}` before
   processing, per Slack's redelivery contract.
5. **Deletions and edits.** `message_deleted` events become explicit
   `ItemKey` removals (the ingestor deletes them from the read model);
   `message_changed` edits are ignored until the next poll refreshes
   the message.
6. **Transport trait for tests.** The websocket sits behind
   `SocketTransport`, and `SlackPlugin::with_socket_connector` injects
   an in-memory fake. Integration tests still drive the real
   `apps.connections.open` against the fake Web API, so the app-token
   handshake is exercised; only the TLS websocket isn't.
7. **Reconnect with backoff.** A closed socket or a `disconnect`
   envelope redials `apps.connections.open` after 1 s doubling to 60 s;
   control messages keep flowing (a `Shutdown` during a dead socket
   still stops the task promptly).

## Alternatives rejected

- **Socket Mode as the only delivery path** — reconnect gaps drop
  events; Slack's own docs recommend a backfill on connect. Keeping the
  poll also gives free edit-sync.
- **Dropping websockets entirely (poll only)** — the plan and DESIGN.md
  promise live delivery; a 20 s minimum poll is not live.
- **A fake WebSocket server for tests** — a real WS handshake + framing
  implementation in the test harness costs more than the transport
  trait and proves nothing extra, since `apps.connections.open` is
  still exercised over real HTTP.

## Consequences

- The channel metadata cache (warmed by every poll) lets socket events
  render channel names and DM counterparts immediately; an event in a
  channel the poll hasn't seen yet renders with a bare channel id until
  the next poll.
- `RawMessage` gained an optional `channel_type` (Socket Mode events
  carry it on the message itself).
