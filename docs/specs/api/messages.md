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
The message is delivered via `Session::send_message`, which atomically
queues it and — if the session is idle — transitions it to `Running` and
spawns its one-shot runner. If a runner is already active, it picks the
message up on its next step.

### `transcript`

```
{ "type": "transcript", "session_id": "a1b2c3d4e5f6g7h8" }
```

Request transcript history.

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
| `"model_message"` | `text` |
| `"model_tool_calls"` | `text`, `tool_calls` |
| `"model_thinking"` | `text` |
| `"tool"` | `text` |
| `"tool_result"` | `tool`, `ok`, `output`, `error` (nullable), `tool_call_id` (nullable) |
| `"system"` | `text` |
| `"compaction"` | `text` |

### `transcript_entry`

```
{
  "type": "transcript_entry",
  "session_id": "a1b2c3d4e5f6g7h8",
  "index": 3,
  "ts": "2026-08-04T20:00:05Z",
  "variant": { "type": "model_message", "text": "..." }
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

### `stage`

```
{ "type": "stage", "stage": 2 }
```

Current planning stage (0–5). Sent on connect and on stage change.

## Live vs Transcript — Same Data, Different Filters

Both sub-tabs render from the SAME transcript entries. The only difference
is the filter:

**Live:** `variant.type` ∈ `{"user", "model_message"}` — human-friendly chat bubbles.

**Transcript:** ALL `variant.type` values — full audit trail with role badges
and formatted content (thinking blocks, tool calls, tool results, system
messages, compaction summaries).

## Session ID on Every Frame

Every `transcript_entry` and `transcript` response carries `session_id`.
The UI NEVER guesses which session a message belongs to. It requests the
transcript for the session it is displaying and renders entries there.
Entries for other sessions update their panels in the background.
