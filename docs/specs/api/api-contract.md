# API Contract — WebSocket transport ↔ orchestrator ↔ Web UI

Status: updated 2026-08-04.
Replaces: separate WS message frames + HTTP transcript endpoint.

## Principle

**Transcript is the single source of truth.** Live chat and full transcript
are TWO VIEWS of the SAME data — the session transcript. No separate
message stream, no fire-and-forget events. Every frame carries `session_id`
so the UI always knows which session it belongs to.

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
Server responds with `sessions` frame.


### `send`

```
{ "type": "send", "session_id": "a1b2c3d4e5f6g7h8", "text": "Продолжай" }
```

Send a message to a specific session. If the session is busy, the message
queues in its inbox and is processed after the current step. If idle,
triggers a new `run_one_step()`.

### `transcript`

```
{ "type": "transcript", "session_id": "a1b2c3d4e5f6g7h8", "limit": 50 }
```

Request transcript history for a session. `limit` caps the number of
entries returned.

## Server → Client

### `transcript`

```
{
  "type": "transcript",
  "session_id": "a1b2c3d4e5f6g7h8",
  "entries": [
    { "index": 1, "ts": "2026-08-04T20:00:00Z", "variant": { "type": "user", "text": "Привет" } },
    { "index": 2, "ts": "2026-08-04T20:00:02Z", "variant": { "type": "model", "text": "Привет! Чем могу помочь?", "reasoning_content": null } }
  ]
}
```

Response to a `transcript` request. Ordered oldest-first. Each entry is
a `MessageVariant` from the session transcript. Empty `entries` array if
no transcript yet.

### `transcript_entry`

```
{
  "type": "transcript_entry",
  "session_id": "a1b2c3d4e5f6g7h8",
  "index": 3,
  "ts": "2026-08-04T20:00:05Z",
  "variant": { "type": "model", "text": "Понял, создаю проект.", "reasoning_content": "The user wants a hello world..." }
}
```

Live transcript entry — pushed to ALL connected clients in real time.
Every new entry in any session's transcript is broadcast immediately.

### `error`

```
{ "type": "error", "text": "something went wrong" }
```

### `status`

```
{ "type": "status", "text": "thinking..." }
```

Optional streaming status from the current session.

### `current_session`

```
{ "type": "current_session", "session_id": "a1b2c3d4e5f6g7h8" }
```

Sent whenever the `current` session pointer changes. The UI uses this to
know which session to display and where to render new `transcript_entry`
frames. Also sent on connect so the client knows the initial state.

### `stage`

```
{ "type": "stage", "stage": 2 }
```

Current planning stage. Sent on connect and on stage change.

## Conversation loop

```
1. User opens page → WS connect ws://localhost:8080/ws
2. Server sends { "type": "current_session", "session_id": "..." }
3. Server sends { "type": "stage", "stage": 0 }
4. UI requests { "type": "transcript", "session_id": "...", "limit": 50 }
5. Server responds with transcript → UI renders
6. User types "Привет" → UI sends { "type": "send", "text": "Привет" }
7. Session processes → transcript_entry frames arrive in real time
8. UI appends entries to the view (Live = filtered, Transcript = all)
9. If current_session changes, UI requests transcript for new session
```

## What the UI renders

**Live sub-tab:** filter `variant.type` ∈ `{"user", "model"}` — render
as chat bubbles. This is the human-friendly conversation view.

**Transcript sub-tab:** show ALL variant types — `"thinking"`,
`"tool_call"`, `"tool_result"`, `"model"`, `"system"`, `"compaction"`,
`"user"`. Each with a role badge and formatted content.

Both tabs show the SAME data — one entry per transcript row. The only
difference is the filter.

## Protocol notes

- Every `transcript_entry` has `session_id` — the UI knows EXACTLY which
  session it belongs to.
- No fire-and-forget events. Everything that appears in the UI is backed
  by a persistent transcript entry.
- No separate HTTP transcript endpoint. Transcript is fetched and streamed
  over the same WebSocket.
- Client reconnects → sends `transcript` requests for current + any
  visible sessions to catch up.
