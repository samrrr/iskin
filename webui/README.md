# IskIn Web UI (M2.8)

Browser chat client for the IskIn WebSocket API. React 19 + TypeScript, bundled
by esbuild.

`crates/iskin_webui/build.rs` drives the whole build and publishes the result
**next to the built executable** as `target/<profile>/webui/`: `index.html` plus
content-hashed `main.<hash>.js` and `style.<hash>.css`. The server serves that
directory, so the binary and its UI travel together — copy the exe plus the
`webui` folder and it works anywhere.

Two tools, two jobs: `tsc --noEmit` type-checks (esbuild strips types without
checking them), esbuild bundles. React ships CJS only — no ESM, no UMD — so a
bundler is not optional here, and `--define:process.env.NODE_ENV` is mandatory
because React's entry point branches on it.

Nothing is written into this source directory by a build.

## Layout

```
src/
├── protocol.ts   # wire types, mirrors docs/specs/api/api-contract.md
├── store.ts      # state + WebSocket + polling. No DOM, no React.
├── ui.tsx        # components; every value comes from the store
└── main.tsx      # mount, then connect
```

The store publishes immutable snapshots and only publishes when something
actually changed, so a 2-second poll that brings identical data re-renders
nothing. React reconciliation is what keeps text selection, hover state and
scroll position alive across polls — the hand-written DOM rebuild it replaced
dropped all three every two seconds.

## Build

```bash
cd webui
npm ci --include=dev   # --include=dev matters: NODE_ENV=production makes npm prune devDeps
npm run check          # tsc --noEmit
npm run build          # esbuild → dist/main.js (local only; the real build publishes to target/)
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
