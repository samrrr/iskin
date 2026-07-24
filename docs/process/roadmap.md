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
CLI flags: `--config` (override path to `folders-config.json`).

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

Implemented as the plan graph, not the flat step list below. Now superseded by [multi-stage planning architecture](../specs/state/planning-architecture.md).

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

Status: ✅ COMPLETE (2026-07-20).

All M3.x items: session registry, disk persistence, escalation/resume,
multi-stream orchestrator, intent decomposition.

---

## Milestone 4 — Planning Architecture Implementation

Status: 📋 PLANNED (2026-07-21). Design: [`planning-architecture.md`](../specs/state/planning-architecture.md).

### M4.1 — Remove old planner, wire Stage 0–5 pipeline

- Delete `iskin_core::planner` (M2.4b single-pass planner)
- Delete `plan-model.md` remnants from types (`PlanNode`, `PlanLeaf`, `PlanGroup`, `PlanEdge`)
- Wire Stage 0 → 1 → 2 → 3 → 4 → 5 entry points in orchestrator
- Each stage produces its output format, passes to the next

### M4.2 — Stage 0: Initial dialogue

Implement user-LLM free-form conversation forming `plan.md`.
Detect transition phrase "Следующая стадия" (exact match).
See: [planning-stage0.md](../specs/state/stage-0.md).

### M4.3 — Stage 1: Strategy generation

Implement 3-stream parallel strategy generation, dedup merge,
N-stream review loop (3 rounds), ranking merge, user selection.
See: [planning-stage1.md](../specs/state/stage-1.md).

### M4.4 — Stage 2: Code-level refinement

Implement plan expansion into atomic items with 3-char IDs,
system-appended testing/review/fix steps, concretize stream,
5-round review loop, user revision UI.
See: [planning-stage2.md](../specs/state/stage-2.md).

### M4.5 — Stage 3: Final verification

Implement N-parallel code verification (one per item),
user-LLM dialogue for merge/split/rewrite, abort word
`ai_zz_plan_back_to_conversation`, final presentation.
See: [planning-stage3.md](../specs/state/stage-3.md).

### M4.6 — Stage 4: Plan execution

Implement orchestrating session managing sequential item execution,
per-item impl sessions with `need info` escalation,
5 item statuses, natural-language user interaction,
plan index persistence for resume.
See: [planning-stage4.md](../specs/state/stage-4.md).

### M4.7 — Stage 5: Cleanup

Implement 5-10 parallel reviewer sessions scanning for LLM artifacts,
dedup merge, M parallel fix sessions (auto for trivial, ask user for complex).
See: [planning-stage5.md](../specs/state/stage-5.md).

---

## Milestone 5 — Web UI & Polish

Status: 📋 PLANNED (2026-07-21).

### M5.1 — Web UI session management

- Suspended session display
- Multi-session view
- Session disk cleanup / GC policies
