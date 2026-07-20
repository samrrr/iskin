# Agent-Loop Session Model — Audit Report

Date: 2026-07-19. Audited against `docs/concepts/stream-model.md` and `docs/concepts/stream-lifecycle.md`.

## Summary

6 divergence points found between the design docs and the current code. All six are addressed in this change.

---

## Issue 1: Transcript Persistence — Flush Only at Termination

**What the docs say:**

> "The transcript must be flushed to disk **immediately** on every tool call and every tool result. Never buffer in memory."

> "This is a hard rule. No deferred writes, no batching, no 'flush on sleep.'"

**What the code does:**

`persist_transcript()` is called only in `send_terminal_status()` — i.e., when the implementation session terminates (TaskSolved, TaskFailed, InsufficientData, etc.), and at shutdown points for conversation/main sessions. The intermediate steps (every LLM call, every tool result) are never flushed.

**Impact:** If the process crashes mid-implementation, all intermediate work is lost. The Web UI can't show live transcript updates via the `/api/stream/{id}/transcript` endpoint. Other streams can't inspect an active implementation session's transcript.

**Fix:** Add `persist_transcript()` calls after every significant transcript modification:
- In `execute_impl_job_inner()`: after every tool result, after LLM thinking.
- In `run_conversation_stream()`: after every user message, after every decomposition/system entry.
- In `run_main_session()`: after receiving intent, after plan dispatch.

---

## Issue 2: Active/Passive State Tracking — Missing

**What the docs say:**

> "Every stream is in exactly one of two states: Active (currently working — waiting for LLM or tool) and Passive (idle — waiting for a message)."

> "A passive stream wakes up only when another stream sends it a message."

**What the code does:**

No explicit Active/Passive state tracking on any session type. The implementation loop emits Waiting/Running stream events (which approximate Active/Passive), but the conversation and main sessions never track or emit their state transitions.

**Impact:** No way to query whether a stream is currently working or idle. The Web UI can't show accurate state for conversation/main sessions.

**Fix:** Add explicit state tracking:
- `SessionState::Active` and `SessionState::Passive` enum.
- Emit `StreamStatus::Running` when becoming Active, `StreamStatus::Waiting` when becoming Passive.
- Apply to all three session types.
- Implementation sessions already partially do this via Waiting/Running events — formalize.

---

## Issue 3: Implementation Session Lifecycle — Fire-and-Forget

**What the docs say:**

> "implementation sessions must be resumable — escalation is a SUSPENSION, not termination."

> "When the stream sleeps: flushes transcript to disk, marks itself passive. The orchestrator stops its async task — nothing runs until the next message."

**What the code does:**

Implementation sessions are spawned via `tokio::task::spawn_blocking` and run to completion. When `InsufficientData` or `ConfirmationRequired` triggers, the session returns `StepResult::Escalated` and the blocking task exits. There is no mechanism to resume a suspended session. The transcript is saved, but the runtime context (LLM slots, in-memory state) is discarded.

**Impact:** After escalation, the user answers the question, but the implementation session cannot continue from where it left off. The full transcript is replayed from scratch — wasting API calls, losing cache warmth, and potentially repeating already-done work.

**Fix:** Make implementation sessions resumable:
- Pass a `Receiver<ResumeData>` to `execute_impl_job_inner`.
- On escalation: save transcript, block on the receiver (park, don't return).
- On resume: append the new data to the transcript, continue the loop.
- The plan executor in `execute_plan_leaves` holds the sender side and coordinates resume.

---

## Issue 4: Communication Through Raw Channels — No Tool Interface

**What the docs say:**

> "Streams communicate by sending each other messages through tools — not through channel primitives."

> "From a stream's perspective, 'send a message to the main session' is a tool call, same as 'write a file' or 'run a command.'"

**What the code does:**

Sessions communicate via raw tokio `mpsc` channels: `IntentRequest` → `IntentOutcome`, `ImplementationJob` → `StepResult`. The transport is embedded in the orchestrator code, not exposed as a tool action. There is no `SendMessage` variant in the `Action` enum.

**Impact:** The LLM can't explicitly decide to send a message — message passing is implicit in the orchestrator's flow. The transcript doesn't record inter-session messages as tool calls, losing audit trail.

**Fix:** Add `SendMessage` to the `Action` enum with `target` (session id/name) and `text` fields. The ToolExecutor handles it by dispatching to the target session's channel. The orchestrator routes these messages.

---

## Issue 5: Tool Enforcement — Convention, Not Guard

**What the docs say:**

> "The main session cannot touch the filesystem — by design. It only manages."

> "Note: the tool table describes the design contract. In the current code, tool access is enforced by convention (the main session's code path never calls tool_executor.execute()), not by the type system. Moving to type-level enforcement is future work."

**What the code does:**

The main session receives `SharedComponents` which contains `tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>`. The main session's `run_main_session()` function never calls `tool_executor.execute()`, but nothing prevents it. This is convention-only enforcement.

**Impact:** A bug in the main session's code path could accidentally call `execute()` and touch the filesystem. Type-level enforcement is future work, but an immediate runtime guard is warranted.

**Fix:** Add a runtime guard: wrap the tool executor for the main session in a newtype that panics on `.execute()`. Since the main session doesn't call it, the guard should never trigger. If a code change accidentally breaks the convention, it fails fast with a clear panic message rather than silently violating the contract.

---

## Issue 6: Pinned Context Files — Never Injected

**What the docs say:**

> "System pre-fills context with the needed files and data at creation time. This context is pinned at the TOP of the context window. It CANNOT be forgotten or lost during context compression."

**What the code does:**

`build_impl_pinned()` creates a `PinnedContext` with `files: Vec::new()` and only `instructions`. The `files` field is never populated. The `build_pinned_entries()` function handles reading files from `pinned.files`, but since it's always empty, no files are ever injected. Only the system prompt instructions get pinned.

**Impact:** Implementation sessions don't receive project files in their pinned context. They discover files through `ListDirectory` + `ReadFile` actions, wasting API calls. More critically, when the context window compacts, these discovered files can be evicted — violating the "CANNOT be forgotten" guarantee.

**Fix:** Populate `PinnedContext.files` with relevant project files when creating implementation jobs. The planner's leaf goal typically references specific files (e.g., "Write loader.rs in crates/iskin_config/"). Extract file paths from the leaf goal and the plan context, and inject those files into the pinned context. At minimum, inject the files referenced in the leaf's goal and any obvious related files (Cargo.toml, AGENTS.md, etc.).
