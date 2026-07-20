# Milestone 2 — Full Architecture

Status: ✅ COMPLETE (2026-07-17). All M2.x items implemented, tested, pushed to main.

## M2.1 — Stream Model Types (types for M2)

`iskin_types`: `StreamKind`, `StreamId`, `StreamMessage`, `Plan`, `PlanStep`, `PinnedContext`, `StepResult`, `Stream` trait.
✅ DONE: `3ff3447`

## M2.2 — WebSocket API Transport

✅ DONE: `38ca1cd` (HTTP), `a2f3533` (WS endpoint)

`iskin` binary starts HTTP server with one WebSocket endpoint at `/ws`.
Single connection handles both send and receive — no polling, no separate POST endpoints.

### Protocol

```
Client → Server:
  { "type": "send", "text": "..." }
  { "type": "history", "limit": 20 }

Server → Client:
  { "type": "message", "id": N, "text": "...", "role": "user"|"iskin", "ts": ... }
  { "type": "history", "messages": [...] }
  { "type": "error", "text": "..." }
  { "type": "status", "text": "thinking..." }   // optional streaming status
```

### Tech

`axum` + `axum::extract::ws` (tokio-tungstenite).
Message store: in-memory `Arc<Mutex<Vec<Message>>>` (later: JSON file on disk).
CLI flags: `--workspace`, `--config`, `--port`.

### Integration test

Connect via WS client → send `{ "type": "send", ... }` → receive `{ "type": "message", ... }` → verify.

## M2.3 — Three Stream Skeletons

✅ DONE: `87d7496` (M2.3a orchestrator), `2d13271` (M2.3b WS→Conversation)

`iskin_core` rewritten: not `run_once()`, but a stream orchestrator.
- conversation session: receives message from API → queues to Session
- main session: receives intent → (currently dummy, spawns one Impl)
- implementation session: wraps the current `run_once()` pipeline
End-to-end: API → conversation → main → impl → response. Same hello-world, but through streams.

## M2.4 — Planning in main session

✅ DONE: `f8f95f1` (M2.4a plan graph model), `42d4dde` (M2.4b Planner), fixes `19e6fb1`, `766bd8d`

Implemented as the plan graph (see `plan-model.md`), not the flat step list below.

Session stops being dumb. Receives intent → calls LLM → builds a `Plan` (list of steps).
Spawns Impl per step (sequential initially). Collects results. Decides: done / failed.

## M2.5 — Pinned Context for implementation sessions

✅ DONE: `fe9197e`

Selector at Impl-creation time pre-fills context with needed files.
This context is marked uncompressable — survives context window compaction.

## M2.6 — Intent Decomposition in conversation session

✅ DONE: `1e8c579`, `4330f75` (DecomposedIntent type), fixes `21e12bb`. Superseded by Two-Stage Decomposer `35782cb` (see `decomposer.md`).

Conversation calls LLM: turns vague user request → structured intent for Session.
Handles clarifications (multi-turn dialog).

## M2.7 — Failure Handling & User Reports

✅ DONE: `e8f22a1` (failure handling, escalation, destructive action confirmation)

Impl fails (e.g. "clang not found") → Session receives failure → forms a clear report → Conversation → User.
User decides next action.

## M2.8 — Web UI (separate mini-project, TypeScript)

✅ DONE: `ed25d98` (chat UI), `5937b2d`/`8545283` (WS transport), `918bb06` (build.rs TS compilation), served from axum `9a45b3e`

Not part of the Rust workspace. Browser chat UI. Calls the HTTP API.

## M2.9 — Parallel implementation sessions

✅ DONE: `8cc52a5`, fixes `a8dfcca` (is_leaf_ready gate, parallel tests)

Session spawns multiple implementation sessions when plan steps are independent.

---

## Milestone 3 — Session Model Implementation

Status: 📋 PLANNED. See [`m3.md`](m3.md) for the full plan.

Six items:
1. Session data model types (Session, Message, PinnedData, Registry)
2. Tool registry with 5-stage validation
3. Tool rename & restructure (read/write/edit/delete/report_to_main/send_message/...)
4. Session registry in orchestrator (Conversation + Main as persistent)
5. Multi-file transcript with compaction
6. Resumable implementation sessions (escalation → Passive, not terminal)

---

## Future (not planned)

- **Tribunal**: monitor LLMs analyzing failures, producing corrective facts
- **Fact cleanup**: deduplication, generalization, contradiction resolution, temporal decay
- **Web UI session management**: suspended session display, multi-session view
