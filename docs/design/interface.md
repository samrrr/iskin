# Communication Interface — How Users Talk to IskIn

Status: captured from Nikita, 2026-07-16. NOT implemented.

## M1: File-Based Chat

Simple, no server. Binary reads/writes `.md` files.

```
~/iskin-workspace/
├── chat/
│   ├── inbox/          # user drops .md messages here
│   │   ├── msg_001.md
│   │   └── msg_002.md
│   └── outbox/         # IskIn writes responses here
│       ├── resp_001.md
│       └── resp_002.md
├── memory/             # fact database (JSON)
├── config/             # config.json + prompts/
└── project/            # working files (what IskIn acts on)
```

**Loop:** user creates `inbox/msg_N.md` → IskIn processes → writes `outbox/resp_N.md`
**Atomicity:** write `.tmp`, rename to `.md` — user never sees partial writes.

## M2+: HTTP API + Web UI

IskIn binary starts an HTTP server. The API is consumed by:
- **Web UI** — separate mini-project (TypeScript, runs in browser)
- **Integration tests** — POST messages, poll for responses

```text
┌─────────────┐     HTTP      ┌──────────────┐     HTTP      ┌─────────────┐
│  Web UI     │ ←──────────→  │  IskIn Core   │ ←──────────→  │  Int. Tests  │
│  (browser)  │               │  (API server)  │               │  (test bin)  │
└─────────────┘               └──────────────┘               └─────────────┘
```

### API (draft)

```
POST /api/send          — user sends a message
  body: { "text": "Создай хелло ворлд" }
  → 200 { "id": "msg_001" }

GET  /api/poll          — check for new response
  → 200 { "messages": [{ "id": "resp_001", "text": "Сделано..." }] }

GET  /api/history       — message history
  → 200 { "messages": [...] }
```

### Conversation loop

```text
1. User sends message via Web UI → POST /api/send
2. IskIn processes through stream model
3. Web UI polls GET /api/poll → receives IskIn's response
4. User reads response, sends next message
```

### Integration test flow

```text
1. Start iskin binary (background process)
2. POST /api/send with test message
3. Poll GET /api/poll until response arrives
4. Assert response content (type 3) or assert non-null (type 2)
5. Stop iskin binary
```

No filesystem manipulation in tests — pure HTTP client.

### API server location

A module inside the `iskin` binary (or a separate `iskin_api` crate if it grows).

### Atomicity

API responses are atomic — either a full message or nothing. No partial writes visible.

### Web UI

Separate mini-project. TypeScript. Runs in browser. Calls the HTTP API. Not part of the Rust workspace.
