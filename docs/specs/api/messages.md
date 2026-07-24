# API Messages — What Server and UI Send Each Other

Status: updated 2026-07-24.
Part of: [`api-contract.md`](api-contract.md).

All messages are JSON with a `{ "type": "...", ... }` envelope.

## Client → Server

### `send`

```
{ "type": "send", "text": "Создай хелло ворлд" }
```

`text` non-empty after trim. IskIn processes through the stream model and
emits messages back as they are ready.

### `history`

```
{ "type": "history", "limit": 20 }
```

Server responds with the last N messages as a single `history` envelope.

## Server → Client: Chat Messages

### `message`

```
{ "type": "message", "id": 3, "text": "Привет", "role": "user", "ts": 1715900000 }
```

A message in the chat. `id` is a monotonic integer (per-session, starting at 1).
`role` is `"user"` or `"iskin"`. `ts` is Unix seconds.

### `history`

```
{ "type": "history", "messages": [ ... ] }
```

Response to a `history` request. Ordered oldest-first. Empty array if no
messages yet. Each element is a `message` object (same fields as above).

### `error`

```
{ "type": "error", "text": "something went wrong" }
```

Error notification (invalid input, internal failure, etc.).

### `status`

```
{ "type": "status", "text": "thinking..." }
```

Optional streaming status. IskIn is processing; more messages will follow.

## Server → Client: Stream Events

Live lifecycle/progress events fanned out to every connected client
alongside chat messages. Fire-and-forget: not stored, so clients that
connect later miss earlier events. Old clients that only speak the chat
protocol simply ignore these frame types.

### `stream_created`

```
{ "type": "stream_created", "stream_id": "impl_s1", "label": "Write main.rs", "stream_type": "impl" }
```

A new stream exists. `stream_type` is an opaque string tag set by the
creating stage (e.g., `"conversation"`, `"main"`, `"impl"`, `"strategy"`,
`"review"`, `"verification"`). Stages define their own types — there is
no fixed enum.

### `stream_status`

```
{ "type": "stream_status", "stream_id": "impl_s1", "status": "completed", "summary": "3 tests pass" }
```

A stream changed lifecycle status. `status` values:

| Status | Extra field |
|--------|-------------|
| `"created"` | — |
| `"running"` | — |
| `"completed"` | `summary: String` |
| `"failed"` | `reason: String` |
| `"escalated"` | `question: String` |

### `thinking`

```
{ "type": "thinking", "stream_id": "impl_s1", "content": "I should create a test", "step": 2 }
```

Reasoning/thinking tokens the LLM produced before an answer. `step` is the
step number within an implementation session; omitted for main-session
planning thoughts. Requires a model that exposes reasoning output
(DeepSeek `reasoning_content`); absent otherwise.

### `action`

```
{ "type": "action", "stream_id": "impl_s1", "step": 1, "action_type": "WriteFile", "detail": "WriteFile src/test.rs" }
```

An executed action within a stream. `action_type` values:

- Filesystem: `ReadFile`, `WriteFile`, `ListDirectory`, `RunCommand`
- Session: `TaskSolved`, `InsufficientData`, `TaskFailed`
- Planning: `PlanCreated`

Rust source of truth: `StreamEvent` / `StreamEventStatus` in
`iskin_types::stream`. Emission points: `iskin_core::orchestrator`;
WS fan-out: `broadcast` channel in `crates/iskin/src/api.rs`.
