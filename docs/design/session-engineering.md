# Session Engineering — Code Changes for the Session Model

Status: 📋 PLANNED (2026-07-19).
Design docs: `stream-model.md`, `stream-lifecycle.md`, `session-structure.md`, `tools.md`.

## What This Is

A concrete list of code changes needed to bring the current M2 codebase
into alignment with the session model. Each item references specific files
and the design doc that describes the target state.

## Phase 1 — Session Data Model

### 1.1 New `session` module in `iskin_types`

**Target:** `session-structure.md` §1.1

Create `crates/iskin_types/src/session.rs`:
- `SessionId(String)` — newtype
- `Session` — id, kind, state, system_prompt, pinned_data, messages, next_message_index, transcript_file_index
- `Message` — index, ts, variant
- `MessageVariant` — Compaction, Facts, Thinking, ToolCall, ToolResult
- `PinnedData` — kind (Plan | FileContent | Instruction), content
- `SessionRegistry` — `HashMap<SessionId, Arc<RwLock<Session>>>`

Export from `iskin_types/src/lib.rs`.

### 1.2 Migrate `TranscriptEntry` → `Message`

**Target:** `session-structure.md` §1.2

Current: `TranscriptEntry` enum in `iskin_types` (Thinking, Action, ActionResult, SystemNudge, Fact).
Replace with `Message { index: u64, ts, variant: MessageVariant }` throughout:
- `iskin_types/src/transcript.rs` — remove or repurpose
- `iskin_core/src/orchestrator.rs` — all `transcript.push(TranscriptEntry::...)` → `session.push(MessageVariant::...)`
- `iskin_tools/src/lib.rs` — ActionResult handling

### 1.3 Message sequence indices

**Target:** `session-structure.md` §3.5

Every `session.push(...)` returns a monotonic `index: u64`. Used for:
- Deduplication when merging transcript files
- Tracking message boundaries during compaction

## Phase 2 — Tool System

### 2.1 Tool registry with validation

**Target:** `tools.md` §2–3

Replace current action-matching (string comparisons in orchestrator) with a `ToolRegistry`:
- `crates/iskin_types/src/tool.rs` — `Tool`, `ToolArgument`, `ArgumentKind`, `ToolRegistry`
- 5-stage validation pipeline: TOOL EXISTS → ARGS KNOWN → REQUIRED PRESENT → TYPES MATCH → PRECONDITIONS
- Each stage produces specific, actionable error messages

### 2.2 Rename and restructure tools

**Target:** `tools.md` §3.1–3.2

| Current | Target | Changes |
|---------|--------|---------|
| `ReadFile` | `read` | + `offset`, `limit` (optional) |
| `WriteFile` | `write` | + `overwrite: Boolean` (default false) |
| — | `edit` (NEW) | `edits: [{old_text, new_text}]` |
| `RunCommand` | `run_command` | + `cwd` (optional) |
| `DeleteFile` | `delete` | + file-exists check |
| `TaskSolved` | `report_to_main(status="solved", ...)` | |
| `InsufficientData` | `report_to_main(status="need_info", ...)` | |
| `TaskFailed` | `report_to_main(status="failed", ...)` | |
| `ListDirectory` | REMOVE | LLM can use `run_command("ls")` or `read` |
| (new)`send_message` | — | Main session only, `target` + `text` |
| (new)`create_plan` | — | Main session only |
| (new)`spawn_impl` | — | Main session only |
| (new)`sleep` | — | Main session only, `seconds: 1–300` |

Files affected:
- `iskin_types/src/action.rs` — replace `Action` enum with tool call struct
- `iskin_core/src/orchestrator.rs` — all action matching, tool dispatch
- `iskin_tools/src/lib.rs` — `ToolExecutor`, tool implementations
- `iskin_prompts/src/lib.rs` — `ACTIONS_DESCRIPTION`, core prompt rendering

### 2.3 Tool availability enforcement

**Target:** `tools.md` §3.2

Each session kind gets a specific tool set:
- Conversation: `report_to_main` only
- Main: `send_message`, `create_plan`, `spawn_impl`, `sleep`
- Impl: `read`, `write`, `edit`, `run_command`, `delete`, `report_to_main`

Enforce at `ToolRegistry` level — calling an unavailable tool = rejection at stage 1.

## Phase 3 — Session Registry

### 3.1 Replace ad-hoc task spawning with registry

**Target:** `session-structure.md` §4

Current: orchestrator spawns `tokio::spawn` / `spawn_blocking` tasks directly.
Target: all sessions live in `SessionRegistry`. Orchestrator creates, looks up, removes sessions.

Files:
- `iskin_core/src/orchestrator.rs` — add `SessionRegistry`, migrate Conversation and Main to be registry-resident
- `iskin/src/main.rs` — init registry, pass to orchestrator

### 3.2 Conversation and Main as persistent sessions

Conversation and Main sessions are created once at startup, live in the registry
until shutdown. They are NOT spawned per-message — they have their own event loops.

### 3.3 Implementation session lifecycle

Implementation sessions are data, not actors. They are created per plan leaf via
`spawn_impl` tool. The orchestrator calls `run_one_step()` on them in a loop.

On `StepResult::Continue` → next step.
On `StepResult::Success` or `Failure` → session removed from registry.
On `StepResult::Escalated` → session stays in registry as Passive data. The
orchestrator moves on. Nothing is parked, no thread is waiting.

When the user responds, their message is pushed into the session transcript, and
`run_one_step()` is called again. Same session id, same function, next step.
Resume is not a special case — it's identical to any other step.

## Phase 4 — Transcript Persistence

### 4.1 Multi-file transcript

**Target:** `session-structure.md` §2

Replace single-file transcript persistence with:
- `{data_dir}/sessions/{id}/index.json`
- `{data_dir}/sessions/{id}/transcript-{index:03}.jsonl`

Already partially implemented: `persist_transcript()` flushes after each tool call (`297bea9`).
Needs adaptation for new file layout and `Message` format.

### 4.2 Compaction

**Target:** `session-structure.md` §3

- Compaction trigger: token budget exceeded, system prompt changed, explicit request
- Creates new Session struct with `transcript_file_index + 1`
- Atomic replacement via `*lock = new_session`
- Old transcript files preserved as history

## Phase 5 — Step-Based Execution (no persistent actors)

### 5.1 Core principle

**Session = data. Execution = `run_one_step()`.**

See `session-structure.md` §1.0.

There is no long-lived async task for a session. No `spawn_blocking` that parks
on a channel. The execution loop is just a `for`/`while` in the orchestrator that
calls `run_one_step()` repeatedly:

```rust
fn run_one_step(session: &mut Session, shared: &SharedComponents) -> StepResult {
    // 1. Inject facts (FactFeed)
    // 2. Build prompt from transcript
    // 3. Call LLM (sync → spawn_blocking per call)
    // 4. Parse response → thinking + action
    // 5. Execute tool (sync → spawn_blocking per call)
    // 6. Push thinking, tool call, tool result to transcript (auto-persist)
    // 7. Return Continue | Success | Failure | Escalated
}

// Orchestrator loop:
async fn run_impl_session(session: &mut Session, shared: &SharedComponents) -> StepResult {
    for _ in 0..max_steps {
        let result = tokio::task::spawn_blocking(|| run_one_step(session, shared)).await?;
        match result {
            StepResult::Continue => continue,
            terminal => return terminal,
        }
    }
    StepResult::Failure { reason: "step limit" }
}
```

`spawn_blocking` is used per LLM call (seconds to a minute), not per session
lifetime (minutes to hours). Between steps, no thread is occupied.

### 5.2 Escalation is not a suspension

When `run_one_step()` returns `StepResult::Escalated { question, session_id }`:

1. The orchestrator's `for` loop breaks — it returns `Escalated` up the call chain.
2. The session is already on disk (auto-persisted after every push).
3. The session's `state` in the registry is `Passive`.
4. No thread waits. No channel is parked on.

The orchestrator processes the next intent (which may be unrelated or may be the
resume for this session).

### 5.3 Resume is not special

When the user responds with `escalated_session_id`:

1. Load session from registry (or from disk if process restarted).
2. Push the user's message into the transcript:
   `session.push(MessageVariant::User { text: user_response })`
3. Call `run_impl_session()` — which calls `run_one_step()` in a loop.
4. The LLM sees the full old transcript + the user's response + continues.

No «continuation mode», no new session id, no different code path. It's the same
`run_one_step()` on the same data with one extra message appended.

### 5.4 What changes in the orchestrator

**Current:** `execute_impl_job` wraps a `spawn_blocking` that runs the full loop
inside and dies on completion. Escalation = `return StepResult::Escalated` which
kills the task. Resume = load transcript, create new job, spawn new task.

**Target:**
- Remove `pursue_resume_intent` — no longer needed.
- `run_one_step()` replaces the inner body of `execute_impl_job_inner`'s loop.
- `run_impl_session()` is a thin async wrapper: `for` loop + `spawn_blocking(|| run_one_step())`.
- `run_main_session` handles resume directly: loads session, pushes user message,
  calls `run_impl_session()`.

### 5.5 Interaction with plan execution

When a plan leaf escalates:
- The leaf's session stays in registry (Passive).
- `execute_plan_leaves` reports `Escalated` up to Main.
- Main sends outcome to Conversation, which asks the user.
- The plan's other independent leaves may continue or also escalate.
- When the user responds, Main loads the leaf's session and calls
  `run_impl_session()` — which picks up from where the LLM left off.

### 5.6 FactFeed continuity

`FactFeed` state (which facts have been injected) is stored in the session's
`messages` — the `MessageVariant::Facts` entries are already in the transcript.
On resume, `FactFeed` is re-initialised from the session's message history:
any facts that appear in existing `Facts` messages are marked as already injected.
The LLM sees the same fact-injection pattern as if there was no interruption.

## Files Summary

| File | Phase | Changes |
|------|-------|---------|
| `iskin_types/src/session.rs` | 1 | NEW — Session, Message, PinnedData, Registry |
| `iskin_types/src/tool.rs` | 2 | NEW — Tool, ToolArgument, ToolRegistry |
| `iskin_types/src/action.rs` | 2 | REPLACE — Action enum → tool calls |
| `iskin_types/src/transcript.rs` | 1 | REMOVE or repurpose |
| `iskin_types/src/stream.rs` | 1 | SessionState already exists (`28417b7`), review |
| `iskin_types/src/lib.rs` | 1 | Export new modules |
| `iskin_core/src/orchestrator.rs` | 1–5 | MAJOR — registry, tool dispatch, compaction, resumability |
| `iskin_core/src/planner.rs` | 2 | Adapt to new tool names |
| `iskin_core/src/intent.rs` | 2 | Adapt to new tool names |
| `iskin_core/src/fact_feed.rs` | 1 | Facts → MessageVariant::Facts |
| `iskin_tools/src/lib.rs` | 2 | MAJOR — new tool implementations, 5-stage validation |
| `iskin_prompts/src/lib.rs` | 2 | New tool descriptions, report_to_main variants |
| `iskin/src/main.rs` | 3 | Init SessionRegistry, pass to orchestrator |
| `iskin/src/api.rs` | 3 | Stream events for session state changes |
| `iskin/tests/*.rs` | all | Update to new tool names and session model |

## Out of Scope (M5+)

Listed for future reference, NOT planned for now:

- Tribunal (monitor LLMs analyzing failures)
- Fact cleanup (deduplication, generalization, decay)
- Web UI session management (suspended session display, multi-session view)
- Session disk cleanup / GC policies
- Compaction summary: explicit LLM call with summarization prompt (deterministic placeholder for now)
