# IskIn Web UI (M2.8)

Minimal browser chat client for the IskIn HTTP API. Plain TypeScript —
no frameworks, no bundlers. `tsc` compiles `src/main.ts` to `dist/main.js`,
which `index.html` loads as an ES module.

## Build

```bash
cd webui
npm install
npm run build    # tsc → dist/main.js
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

The **API base** field in the header points at the IskIn server
(default `http://127.0.0.1:8080`) and is persisted to `localStorage`.

## API contract

The client is typed against `docs/design/api-contract.md`:

- `POST /api/send` `{ "text": "..." }` → `{ "id": "msg_<uuid>" }`
- `GET /api/poll` → `{ "messages": [{ "id", "text", "timestamp" }] }` —
  drains the outbound queue; each message is returned exactly once.
  Polled every second; paused while the tab is hidden.
- `GET /api/history` → `{ "messages": [{ "id", "from", "text", "timestamp" }] }` —
  loaded once on page load.
- Errors: `400`/`500` with `{ "error": "<reason>" }` — surfaced in a
  dismissible status line; polling keeps retrying (the server may not be
  up yet).
