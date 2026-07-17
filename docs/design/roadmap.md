# Milestone 2 — Full Architecture

Status: decomposed 2026-07-17. NOT implemented.

## M2.1 — Stream Model Types (types for M2)

`iskin_types`: `StreamKind`, `StreamId`, `StreamMessage`, `Plan`, `PlanStep`, `PinnedContext`, `StepResult`, `Stream` trait.
✅ DONE: `3ff3447`

## M2.2 — HTTP API Transport

`iskin` binary starts HTTP server: `POST /api/send`, `GET /api/poll`, `GET /api/history`.
CLI flags: `--workspace`, `--config`, `--port`.
Integration test calls the API.

## M2.3 — Three Stream Skeletons

`iskin_core` rewritten: not `run_once()`, but a stream orchestrator.
- Conversation stream: receives message from API → queues to Main
- Main stream: receives intent → (currently dummy, spawns one Impl)
- Impl stream: wraps the current `run_once()` pipeline
End-to-end: API → conversation → main → impl → response. Same hello-world, but through streams.

## M2.4 — Planning in Main Stream

Main stops being dumb. Receives intent → calls LLM → builds a `Plan` (list of steps).
Spawns Impl per step (sequential initially). Collects results. Decides: done / failed.

## M2.5 — Pinned Context for Impl Streams

Selector at Impl-creation time pre-fills context with needed files.
This context is marked uncompressable — survives context window compaction.

## M2.6 — Intent Decomposition in Conversation Stream

Conversation calls LLM: turns vague user request → structured intent for Main.
Handles clarifications (multi-turn dialog).

## M2.7 — Failure Handling & User Reports

Impl fails (e.g. "clang not found") → Main receives failure → forms a clear report → Conversation → User.
User decides next action.

## M2.8 — Web UI (separate mini-project, TypeScript)

Not part of the Rust workspace. Browser chat UI. Calls the HTTP API.

## M2.9 — Parallel Impl Streams

Main spawns multiple Impl streams when plan steps are independent.

---

## Future

### Milestone 3 — Tribunal (Monitor LLMs)

After-action analysis. LLMs should not repeat the same errors.
On Impl failure, monitor LLM analyzes log → corrective fact → stored in memory → blocks future attempts.

### Milestone 4 — Fact Cleanup (Garbage Collection)

Deduplication, generalization ("no compilers" vs "no gcc" + "no clang" + "no rustc"),
contradiction resolution, temporal decay, fact compaction.
