# API Contract — WebSocket transport ↔ orchestrator ↔ Web UI

Status: updated 2026-08-27.
Replaces: separate WS message frames + HTTP transcript endpoint.

## Principle

**Transcript is the single source of truth.** Live chat and full transcript
are TWO VIEWS of the SAME data — the session transcript. The server pushes
nothing on its own: the client asks for what it needs and polls. Every
transcript frame carries `session_id` so the UI always knows which session
it belongs to.

## WebSocket endpoint

```
ws://127.0.0.1:8080/ws
```

One persistent connection. No separate HTTP endpoints for transcript.

## Client → Server

### `sessions`

```
{ "type": "sessions" }
```

Request list of all sessions in the registry.
Server responds with a `sessions` frame.

### `send`

```
{ "type": "send", "session_id": "stage0_dialogue", "text": "Продолжай" }
```

Send a message to a specific session. If the session is busy, the message
queues and is processed after the current step. If idle, it spawns the
session's one-shot runner. `text` must be non-empty; an unknown
`session_id` returns an `error` frame.

No frame is sent back on success — the reply lands in the transcript, which
the client fetches separately.

### `transcript`

```
{ "type": "transcript", "session_id": "stage0_dialogue" }
```

Request transcript history for a session. Server responds with a
`transcript` frame; an unknown session yields an empty `entries` array.

### `session_info`

```
{ "type": "session_info", "session_id": "stage0_dialogue" }
```

Request the operator-facing detail for one session: tools, system prompt,
counters. Answered on demand rather than folded into `sessions`, which the UI
polls every two seconds and which must stay small -- a system prompt is
kilobytes and does not change while a session runs.

### `stage`

```
{ "type": "stage" }
```

Ask which pipeline stage is active. Server responds with a `stage` frame.

### `set_stage`

```
{ "type": "set_stage", "stage": 2 }
```

System-level stage switch: set the current stage to any stage `0..=5`. This
is how the pipeline is restarted, rewound, or jumped forward — stages
themselves are strictly linear and never jump (see
[`state/architecture.md`](../state/architecture.md)).

The request is queued for the stage-machine loop, which picks it up on its
next tick, tears down the current stage, and builds the target one. Values
above 5 return an `error` frame. The server echoes a `stage` frame with the
requested stage.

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
      "tools": ["advance_from_0_to_next_stage", "delete", "edit", "read", "run_command", "write"]
    }
  ]
}
```

Every session currently in the registry, **sorted by `id`** so the listing and
the UI's auto-selection are stable across polls. `kind` is the session's
opaque type tag (`conversation`, `implementation`, …). `mode` is `"dialogue"`
(the session talks to the user) or `"internal"` (background work). `state` is
`"running"` or `"idle"`. `mode` and `state` are `null` when the session was
locked at read time. `tools` lists the session's callable tools, sorted —
**operator-facing only**: the LLM learns about tools from the API `tools`
array, never from this frame.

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
    "tools": ["advance_from_0_to_next_stage", "delete", "edit", "read", "run_command", "write"],
    "system_prompt": "# Stage 0 — Requirements Gathering\n\n…",
    "message_count": 2,
    "token_estimate": 26,
    "compaction_count": 0,
    "transcript_file_index": 0,
    "pinned_data_count": 0
  }
}
```

Detail for the session named in the request. `info` is `null` when the session
is not in the registry (it may have finished) -- the UI says so rather than
rendering an empty shell.

`system_prompt` is the **resolved** prompt: `{storage_dir}` and
`{workspace_dir}` already substituted, so what the Info tab shows is what the
model was actually given. `tools` is sorted, and empty for a session with no
runtime attached (one loaded from disk). Unlike `sessions`, this handler takes a
blocking read: it answers a deliberate click, and reporting nothing because a
worker held the lock would be worse than waiting a moment.

### `transcript`

```
{
  "type": "transcript",
  "session_id": "stage0_dialogue",
  "entries": [
    { "variant": { "type": "system", "text": "…resolved system prompt…" }, "ts": null },
    { "index": 0, "ts": "2026-08-27T20:00:00Z", "variant": { "type": "user", "text": "Привет" } },
    { "index": 1, "ts": "2026-08-27T20:00:02Z", "variant": { "type": "model_message", "text": "Привет! Чем могу помочь?" } }
  ]
}
```

Response to a `transcript` request. Ordered oldest-first. The first entry is
a synthetic `system` entry carrying the resolved system prompt (no `index`,
`ts: null`); the rest are `Message` records from the session transcript.

### `stage`

```
{ "type": "stage", "stage": 2 }
```

The active pipeline stage `0..=5`. Sent in response to `stage` and echoed
after `set_stage`.

### `error`

```
{ "type": "error", "text": "no such session" }
```

Sent for malformed frames, empty `send` text, unknown `session_id`, and an
out-of-range `set_stage`.

## Conversation loop

```
1. User opens page → WS connect ws://localhost:8080/ws
2. UI sends { "type": "sessions" } and { "type": "stage" }
3. UI auto-selects the first session, sends { "type": "transcript", "session_id": "..." }
4. Server responds with transcript → UI renders
5. User types "Привет" → UI sends { "type": "send", "session_id": "...", "text": "Привет" }
6. Session processes; the reply is appended to the transcript on disk
7. UI polls (sessions + stage + transcript of the selected session) every 2s
8. UI diffs the transcript and renders only new entries
```

Polling — not server push — is what keeps the UI current, including sessions
created later by a stage (e.g. Stage 1 strategy sessions) and stage changes
made by the pipeline itself.

## What the UI renders

The UI follows the **active dialogue session**: of the sessions whose `mode`
is `"dialogue"`, it selects the last one in id order (ids sort in pipeline
order: `stage0_dialogue` … `stage4_orchestrator`, `stage5_dialogue`). When a
stage advances and brings up its own dialogue session, the UI switches to it,
so the user is never left on a finished stage's transcript. A manual
selection is respected until the next dialogue session appears.

Transcript entries are tagged by `variant.type` (snake_case
`MessageVariant`): `system`, `user`, `model_thinking`, `model_tool_calls`,
`model_message`, `tool`, `compaction`, `tool_result`.

**Live sub-tab:** only `user`, `model_message`, and `model_tool_calls` —
rendered as chat bubbles. A `model_tool_calls` entry with empty text renders
as `[calling: tool_a, tool_b]`.

**Transcript sub-tab:** every variant type, each with a role badge and
formatted content (tool calls show parsed arguments; `tool_result` shows the
output or the error).

Both tabs show the SAME data — one entry per transcript row. The only
difference is the filter.

**Stage tab:** the current stage, `Stage 0…5` buttons that issue `set_stage`,
and one row per session showing its state and its tool list.

## Protocol notes

- Every transcript frame carries `session_id` — the UI knows EXACTLY which
  session it belongs to.
- No fire-and-forget events: everything the UI shows is backed by a
  persistent transcript entry on disk.
- No separate HTTP transcript endpoint. Everything goes over the same
  WebSocket.
- Client reconnects → the poll loop restarts and re-requests sessions,
  stage, and the selected transcript, so no catch-up protocol is needed.
