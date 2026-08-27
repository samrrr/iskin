# Session Model — How IskIn Works

Status: ✅ IMPLEMENTED (M2.3–M2.9, complete 2026-07-17).
Planning: [multi-stage architecture](../specs/state/architecture.md).

## Agent Identity

IskIn is a **single system, single process**. Multiple reasoning sessions
run inside one process. There are no agent boundaries. Which session types
exist is defined by each planning stage — see
[`architecture.md`](../specs/state/architecture.md).

**Shared state is NOT yet implemented.** An ENV model — a shared
representation of the environment (files, project structure, context) — is
planned for a future milestone. Currently, all state lives in session
transcripts. Sessions communicate through tools, sending each other messages.
The transport mechanism is an implementation detail.

## Sessions Are Self-Contained

Every session is a **self-contained reasoning unit** — its own transcript,
tool set, and runtime dependencies (LLM caller + callbacks), attached via
`.with_runtime(...)`. No persistent async tasks. Between steps the session
is idle data in the registry (`SessionState::Idle`). See
[`session-structure.md`](session-structure.md).

Session states (`Running`/`Idle`) and lifecycle:
[`session-lifecycle.md`](session-lifecycle.md).

## Session Types Are Owned by Stages

There is no fixed global list of session types. Each **stage** (planning
stage 0–5, or the orchestrator's main loop) defines its own session kinds
internally:

- The stage creates sessions, sets their `kind`, `system_prompt`, and `tools`.
- Externally, only the `Session` struct is visible — `kind` is an opaque tag
  used by the stage for its own logic.
- The user interacts with a dialogue session; the WebUI renders the
  transcript of the session the user is viewing (identified by `session_id`).

Examples (not an exhaustive list):

| Stage | Session kinds created |
|---|---|
| Stage 1 | PlanningStrategy, PlanningReview, PlanningMerge, PlanningFix |
| Stage 3 | Verification |
| Stage 4 | Orchestrator, Implementation |
| Stage 5 | CleanupReview, CleanupDialogue, Fix |

These are defined in each stage's code, not in a global registry of types.

## Sessions Think on Transcripts

Every session works on an **accumulated transcript** of its own messages:
thinking, tool calls, tool results, and system messages. The model receives
the transcript compacted from the top (pinned context intact).

## See also

- [Session Structure](session-structure.md) — data model, transcript, registry
- [Session Lifecycle](session-lifecycle.md) — Running/Idle, lifecycle, tool sets
- [Interface](../specs/api/user-interface.md) — how users talk to IskIn
- [LLM & KV-cache](../specs/llm/llm-and-cache.md) — why transcripts are append-only
