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

Implementation sessions are created per plan leaf via `spawn_impl` tool.
On completion (`report_to_main status="solved"`) → removed from registry.
On escalation (`status="need_info"`) → stays in registry, Passive state.
On failure (`status="failed"`) → stays in registry, Main decides next action.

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

## Phase 5 — Resumable Implementation Sessions

### 5.1 Escalation as suspension

**Target:** `stream-lifecycle.md` §"Wake and Sleep"

Current: `InsufficientData` / escalation is a terminal `return` from `execute_impl_job_inner`.
Target: escalation transitions the session to Passive. When Main sends clarification,
the session wakes up, loads its state, and continues from where it stopped.

### 5.2 State preservation

On escalation, the session's `messages`, `next_message_index`, `pinned_data` are
preserved. The session stays in the registry. A message from Main triggers wake-up.

### 5.3 Continuation mode

Alternative to full actor model: on escalation, Main receives the session state,
and when the user responds, Main spawns a NEW implementation session with the old
transcript pre-populated. Simpler, avoids persistent actors. Decision TBD.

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
- Compaction summary via LLM (deterministic for now)
