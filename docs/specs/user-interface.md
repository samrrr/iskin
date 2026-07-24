# Communication Interface — How Users Talk to IskIn

Status: ✅ IMPLEMENTED — M2.2 WebSocket endpoint (38ca1cd, a2f3533), M2.8 WebUI (ed25d98).

## M1: File-Based Chat

Simple, no server. Binary reads/writes `.md` files.
See git history for details. Superseded by M2 WebSocket API.

## M2+: WebSocket API + Web UI

IskIn binary starts an HTTP server with one WebSocket endpoint: `ws://localhost:<port>/ws`.
Single persistent connection handles send + receive. No polling, no separate POST endpoints.

The API is consumed by:
- **Web UI** — separate mini-project (TypeScript, runs in browser). Opens WS connection. One connection = everything.
- **Integration tests** — WS client, same protocol, verify responses.

### Protocol

All messages are JSON. Both directions use the same `{ "type": "...", ... }` envelope.

**Client → Server:**

```
{ "type": "send", "text": "Создай хелло ворлд" }
  → IskIn processes through stream model
  → emits messages back as they're ready

{ "type": "history", "limit": 20 }
  → server responds with last N messages
```

**Server → Client:**

```
{ "type": "message", "id": 3, "text": "Привет", "role": "user", "ts": 1234567 }
  — a message in the chat (user or iskin)

{ "type": "history", "messages": [ ... ] }
  — response to history request

{ "type": "error", "text": "something went wrong" }
  — error notification

{ "type": "status", "text": "thinking..." }
  — optional streaming status (iskin is processing)
```

### Conversation loop

```
1. User opens page → WS connect ws://localhost:8080/ws
2. Page sends { "type": "history", "limit": 20 }
3. Server responds with previous messages → page renders chat
4. User types "Создай хелло ворлд" → page sends { "type": "send", "text": "..." }
5. Server processes through stream model
6. Server sends { "type": "message", ... } for each new message
7. Page updates in real-time
```

### Message store

In-memory for M2.2 (`Arc<Mutex<Vec<Message>>>`).
Later: JSON file on disk with atomic writes (write `.tmp` → rename to `.json`).

### API server location

A module inside the `iskin` binary: `crates/iskin/src/api.rs`.
If it grows: separate `iskin_api` crate.

### Tech

- `axum` + `axum::extract::ws` (tokio-tungstenite under the hood)
- `tokio` runtime
- CLI: `iskin --config <path> --port <port>` (overrides `bin/folders-config.json`)

### Integration test flow

```
1. Start iskin binary (background process)
2. Open WS connection
3. Send { "type": "send", "text": "..." }
4. Wait for { "type": "message", "role": "iskin" }
5. Assert response content (type 3) or assert non-null (type 2)
6. Close connection, stop binary
```

### Web UI

Separate mini-project. TypeScript. Runs in browser. Opens WS to iskin. Not part of the Rust workspace.
