# API Messages — What Server and UI Send Each Other

Status: updated 2026-08-27.
Part of: [`api-contract.md`](api-contract.md).

All messages are JSON with a `{ "type": "...", ... }` envelope.
Transcript entries carry `session_id` — every frame identifies its session.
The server never pushes: the UI requests and polls.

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

### `sessions`

```
{ "type": "sessions" }
```

Request the registry listing.

### `session_info`

```
{ "type": "session_info", "session_id": "stage0_dialogue" }
```

Request one session's detail: tools, resolved system prompt, counters. Not part
of the polled listing -- fetched when the operator opens the Info tab.

### `stage`

```
{ "type": "stage" }
```

Ask which pipeline stage is active.

### `set_stage`

```
{ "type": "set_stage", "stage": 2 }
```

System-level stage switch: set the current stage to any stage `0..=5`.
Targets above 5 return an `error`. The server echoes a `stage` frame.

## Server → Client

### `sessions`

```
{
  "type": "sessions",
  "sessions": [
    {
      "id": "stage0_dialogue",
      "kind": "conversation",
      "label": "stage0_dialogue",
      "state": "idle",
      "mode": "dialogue",
      "tools": ["read", "write"]
    }
  ]
}
```

Every session in the registry, sorted by `id`, with its opaque `kind` tag,
`mode` (`"dialogue"` / `"internal"`), `state` (`"running"` / `"idle"`), and
sorted `tools` list. `mode` and `state` are `null` when the session was
locked at read time. `tools` is operator-facing only — the LLM receives tool
definitions in the API `tools` array.

### `session_info`

```
{
  "type": "session_info",
  "session_id": "stage0_dialogue",
  "info": {
    "id": "stage0_dialogue",
    "kind": "conversation",
    "mode": "dialogue",
    "state": "idle",
    "tools": ["read", "write"],
    "system_prompt": "# Stage 0 — …",
    "message_count": 2,
    "token_estimate": 26,
    "compaction_count": 0,
    "transcript_file_index": 0,
    "pinned_data_count": 0
  }
}
```

Detail for one session. `info` is `null` when the session is not in the
registry. `system_prompt` is resolved (placeholders substituted), so it is what
the model was actually given.

### `transcript`

```
{
  "type": "transcript",
  "session_id": "a1b2c3d4e5f6g7h8",
  "entries": [ ... ]
}
```

Transcript history response. The first entry is a synthetic `system` entry
carrying the resolved system prompt (no `index`, `ts: null`); the rest are
`{ index, ts, variant }` records.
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

### `error`

```
{ "type": "error", "text": "no such session" }
```

Malformed frames, empty `send` text, unknown `session_id`, out-of-range
`set_stage`.

### `stage`

```
{ "type": "stage", "stage": 2 }
```

The active pipeline stage (0–5). Sent in response to `stage` and echoed
after `set_stage`.

## Live vs Transcript — Same Data, Different Filters

Both sub-tabs render from the SAME transcript entries. The only difference
is the filter:

**Live:** `variant.type` ∈ `{"user", "model_message", "model_tool_calls"}` —
human-friendly chat bubbles. A `model_tool_calls` entry with empty text
renders as `[calling: …]`.

**Transcript:** ALL `variant.type` values — full audit trail with role badges
and formatted content (thinking blocks, tool calls, tool results, system
messages, compaction summaries).

## Session ID on Every Frame

Every `transcript` response carries `session_id`. The UI NEVER guesses which
session a message belongs to: it requests the transcript for the session it
is displaying and renders entries there. Its 2s poll loop re-requests the
session list, the stage, and the selected transcript, then renders only the
entries it has not seen yet.
