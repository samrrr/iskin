# API Messages — What Server and UI Send Each Other

Status: updated 2026-08-04.
Part of: [`api-contract.md`](api-contract.md).

All messages are JSON with a `{ "type": "...", ... }` envelope.
Transcript entries carry `session_id` — every frame identifies its session.

## Client → Server

### `send`

```
{ "type": "send", "session_id": "a1b2c3d4e5f6g7h8", "text": "Продолжай" }
```

Send a message to a specific session. `text` non-empty after trim.
If the session is busy (`is_running = true`), the message is added to
its inbox (`pending_messages`) and processed when the current step
completes. If the session is idle (`is_running = false`), the message
triggers a new `run_one_step()` call.

### `transcript`

```
{ "type": "transcript", "session_id": "a1b2c3d4e5f6g7h8", "limit": 50 }
```

Request transcript history. `limit` caps entry count.

## Server → Client

### `transcript`

```
{
  "type": "transcript",
  "session_id": "a1b2c3d4e5f6g7h8",
  "entries": [ ... ]
}
```

Transcript history response. Each entry = `{ index, ts, variant }`.
`variant` mirrors `MessageVariant` from the session model:

| `variant.type` | Extra fields |
|---|---|
| `"user"` | `text` |
| `"model"` | `text`, `reasoning_content` (nullable), `tool_calls` (nullable) |
| `"thinking"` | `text` |
| `"tool_call"` | `tool`, `arguments` |
| `"tool_result"` | `ok`, `output`, `error` (nullable) |
| `"system"` | `text` |
| `"compaction"` | `text` |

### `transcript_entry`

```
{
  "type": "transcript_entry",
  "session_id": "a1b2c3d4e5f6g7h8",
  "index": 3,
  "ts": "2026-08-04T20:00:05Z",
  "variant": { "type": "model", "text": "...", "reasoning_content": null }
}
```

Live transcript entry — broadcast to all connected clients in real time.
Same `variant` structure as `transcript` entries.

### `error`

```
{ "type": "error", "text": "something went wrong" }
```

### `status`

```
{ "type": "status", "text": "thinking..." }
```

Transient processing status from the current session.

### `current_session`

```
{ "type": "current_session", "session_id": "a1b2c3d4e5f6g7h8" }
```

Sent on connect and when `SessionRegistry.current` changes. The UI uses
this to know which session is active and where to render new entries.

### `stage`

```
{ "type": "stage", "stage": 2 }
```

Current planning stage (0–5). Sent on connect and on stage change.

## Live vs Transcript — Same Data, Different Filters

Both sub-tabs render from the SAME transcript entries. The only difference
is the filter:

**Live:** `variant.type` ∈ `{"user", "model"}` — human-friendly chat bubbles.

**Transcript:** ALL `variant.type` values — full audit trail with role badges
and formatted content (thinking blocks, tool calls, tool results, system
messages, compaction summaries).

## Session ID on Every Frame

Every `transcript_entry` and `transcript` response carries `session_id`.
The UI NEVER guesses which session a message belongs to. When
`current_session` changes, the UI requests transcript for the new session
and starts rendering entries there. Entries for other sessions update
their panels in the background.
