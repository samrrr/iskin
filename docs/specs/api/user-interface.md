# Communication Interface — How Users Talk to IskIn

Status: ✅ IMPLEMENTED — M2.2 WebSocket endpoint (38ca1cd, a2f3533), M2.8 WebUI (ed25d98).

## M1: File-Based Chat

Simple, no server. Binary reads/writes `.md` files.
See git history for details. Superseded by M2 WebSocket API.

## M2+: WebSocket API + Web UI

IskIn binary starts an HTTP server with one WebSocket endpoint:
`ws://localhost:<port>/ws`. Single persistent connection handles send + receive.

Full protocol specification, message format, conversation loop, integration test
flow, and tech stack: see [api-contract.md](api-contract.md).

CLI: `iskin --config <path> --port <port>` (overrides `bin/folders-config.json`).

### Web UI

Separate mini-project. TypeScript. Runs in browser. Opens WS to iskin. Not part of the Rust workspace.

### Historical: M1 File-Based Chat

Superseded by M2 WebSocket API. See git history for details.
