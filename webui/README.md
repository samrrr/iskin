# IskIn Web UI (M2.8)

Minimal browser chat client for the IskIn WebSocket API. Plain TypeScript —
no frameworks, no bundlers. `tsc` compiles `src/main.ts`, and
`crates/iskin_webui/build.rs` publishes the result **next to the built
executable** as `target/<profile>/webui/`: `index.html` plus content-hashed
`main.<hash>.js` and `style.<hash>.css`. The server serves that directory, so
the binary and its UI travel together — copy the exe plus the `webui` folder
and it works anywhere.

Nothing is written into this source directory by a build. `npm run build` below
is for local type-checking convenience only and drops its output in `dist/`
(git-ignored, not served).

## Build

```bash
cd webui
npm ci
npm run build    # tsc → dist/main.js (local only; the real build publishes to target/)
npm run check    # tsc --noEmit (type-check only)
```

## Run

Serve the `webui/` directory with any static file server, e.g.:

```bash
cd webui
python3 -m http.server 9000
# open http://127.0.0.1:9000/
```

Opening `index.html` directly from disk (`file://`) also works — the API
serves permissive CORS headers.

The **WS** field in the header points at the IskIn server
(default `http://127.0.0.1:8080`) and is persisted to `localStorage`.
The client converts the `http://` base to `ws://` for the WebSocket connection.

## Protocol

The client connects to a single WebSocket endpoint (`/ws`) and uses a JSON
envelope protocol — no polling, no separate REST endpoints. See
`docs/specs/user-interface.md` for the authoritative spec.

### Message types

**Client → Server:**
- `{ "type": "send", "text": "…" }` — send a message
- `{ "type": "history", "limit": 50 }` — request chat history

**Server → Client:**
- `{ "type": "message", "id": 3, "text": "…", "role": "user"|"iskin", "ts": 1721200000 }` — a chat message
- `{ "type": "history", "messages": [ … ] }` — history response
- `{ "type": "error", "text": "…" }` — server error (shown in dismissible banner)
- `{ "type": "status", "text": "thinking…" }` — server processing indicator

### Connection lifecycle

1. Open page → WebSocket connect → green dot
2. On connect: send `{ "type": "history", "limit": 50 }`
3. Messages arrive in real-time; typing indicator shown on `status` events
4. Auto-reconnect with exponential backoff (1s → 2s → 4s → … → 30s max)
5. Connection pauses when the tab is hidden (`visibilitychange`) and resumes on return
6. History is re-requested on every (re)connect

### Connection status indicator

- 🟡 Yellow = connecting
- 🟢 Green = connected
- 🔴 Red = disconnected
