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

Implemented as the plan graph, not the flat step list below. Now superseded by [multi-stage planning architecture](../specs/planning-architecture.md).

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

Status: ✅ COMPLETE (2026-07-20). All M3.x items implemented, tested, pushed to main. See [`m3.md`](m3.md) for realization notes.

---

## Milestone 4 — Planning Architecture Implementation

Status: 📋 PLANNED (2026-07-21). Design: [`planning-architecture.md`](../specs/planning-architecture.md).

### M4.1 — Remove old planner, wire Stage 0–5 pipeline

- Delete `iskin_core::planner` (M2.4b single-pass planner)
- Delete `plan-model.md` remnants from types (`PlanNode`, `PlanLeaf`, `PlanGroup`, `PlanEdge`)
- Wire Stage 0 → 1 → 2 → 3 → 4 → 5 entry points in orchestrator
- Each stage produces its output format, passes to the next

### M4.2 — Stage 0: Initial dialogue

- User-LLM free-form conversation forming `plan.md`
- LLM asks clarifying questions, records/adjusts plan
- Transition trigger: "Следующая стадия" (exact phrase, entire message)
- Output: free-form `plan.md`, no structure validation

### M4.3 — Stage 1: Strategy generation

- 3 parallel streams (Minimal Fix / Balanced / Deep Fix)
- Merge #1: dedup only
- N parallel review threads, 3-round adversarial fix loop
- Verdicts: `ok` / `fixable` / `destroy`
- Merge #2: rank survivors
- User picks: accept / modify / reject all
- Output format: `# Title`, `## Plan` (numbered), `## Pros`, `## Cons`
- Structure validation: 20 retries → fatal error

### M4.4 — Stage 2: Code-level refinement

- 1 LLM stream: expand selected plan into atomic sub-items
- Items use 3-char random IDs (`a3k`, `bf7`, `xq2`)
- System appends 3 mandatory steps: Testing, Review, Fix
- Concretize stream fills testing+review specifics
- Review loop: 5 rounds
- User reviews: accept / revise / reject+restart / write own
- Output: `plan.md` index + per-item `.md` files
- Structure validation: index table + file count match

### M4.5 — Stage 3: Final verification

- N parallel streams (one per item) verify against actual code on disk
- Each reads real files, checks feasibility, may suggest split
- User-LLM dialogue: merge / split / rewrite / reorder items
- Special abort word: `ai_zz_plan_back_to_conversation`
- Final presentation: accept / modify / full abort
- Structure validation: valid verdict enum

### M4.6 — Stage 4: Plan execution

- Orchestrating thread manages sequential item execution
- One impl session per item (directive: "implement ONLY this")
- 5 item statuses: ⏳ queued, 🔄 in progress, ✅ done, ❌ failed, ℹ️ need info
- Only ⏳ queued items mutable — past is past
- User communicates via natural language, orchestrator never stops
- `plan.md` index updated as items progress
- Resume after gateway restart via plan index

### M4.7 — Stage 5: Cleanup

- 5-10 parallel reviewer sessions scan code for LLM artifacts
- Finding types: unused_variable, unfinished_code, dead_code, plan_comment, debug_leftover, inconsistency, missing_error_handling
- Merge stream: dedup only
- M parallel fix sessions: trivial/minor → auto, complex → ask user
- Fire-and-forget pipeline, no orchestrator

---

## Milestone 5 — Tribunal & Memory Cleanup

Status: 📋 PLANNED (2026-07-21).

### M5.1 — Tribunal (Monitor LLMs)

- Monitor LLM analyzes failures, produces corrective facts
- Corrective facts proactively block doomed actions
- Integration with Stage 4 execution: check corrective facts before spawning impl

### M5.2 — Fact cleanup

- Duplicate detection: same fact from different sources → merge
- Generalization: "no gcc" + "no clang" + "no rustc" → "no compilers"
- Contradiction resolution: lower confidence, flag for review
- Temporal decay GC: facts below threshold + expired TTL → archive
- Fact compaction: merge related facts into summaries

### M5.3 — Web UI session management

- Suspended session display
- Multi-session view
- Session disk cleanup / GC policies
