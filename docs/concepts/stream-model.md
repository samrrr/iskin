# Stream Model — How IskIn Works

Status: ✅ IMPLEMENTED (M2.3–M2.9, complete 2026-07-17).
Planning: replaced by [multi-stage architecture](../specs/state/architecture.md).

## Agent Identity

IskIn is a **single system, single process**. Multiple reasoning streams
run inside one process. There are no agent boundaries. Which session types
exist is defined by each planning stage — see
[`architecture.md`](../specs/state/architecture.md).

**Shared memory is the foundation.** All streams share one `WorldModel` —
a single source of truth. Separate agents with separate memory would need
to synchronise through messages, introducing latency and inconsistency.
Shared memory means every stream sees the same state immediately.

Streams communicate through tools — sending each other messages. The transport
mechanism is an implementation detail.

## Streams Are Sessions

Every stream is a **session** — data + `run_one_step()`. No persistent async
tasks, no parked threads. Between steps, the session is Passive data in the
registry. See [`session-structure.md`](session-structure.md) §1.0.

Session states (Active/Passive) and lifecycle: [`stream-lifecycle.md`](stream-lifecycle.md).

## Session Types Are Owned by Stages

There is no fixed global list of session types. Each **stage** (planning
stage 0–5, or the orchestrator's main loop) defines its own session kinds
internally:

- The stage creates sessions, sets their `kind`, `system_prompt`, and `tools`.
- Externally, only the `Session` struct is visible — `kind` is an opaque tag
  used by the stage for its own logic.
- A stage that needs user interaction designates one session as the
  **current session** — the WebUI renders this session's transcript.

Examples (not an exhaustive list):

| Stage | Session kinds created |
|---|---|
| Orchestrator | Conversation, Main, Implementation |
| Stage 1 | PlanningStrategy, PlanningReview, PlanningMerge, PlanningFix |
| Stage 3 | Verification |
| Stage 4 | Orchestrator, Implementation |
| Stage 5 | CleanupReview, Fix |

These are defined in each stage's code, not in a global registry of types.

## Streams Think on Transcripts

Every stream works on an **accumulated transcript** of its own messages:
thinking, tool calls, tool results, and system messages. The model receives
the transcript compacted from the top (pinned context intact).

## See also

- [Session Structure](session-structure.md) — data model, transcript, registry
- [Stream Lifecycle](stream-lifecycle.md) — active/passive, wake/sleep, tool sets
- [Interface](../specs/api/user-interface.md) — how users talk to IskIn
- [LLM & KV-cache](../specs/llm/llm-and-cache.md) — why transcripts are append-only
