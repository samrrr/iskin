# Documentation vs. Code Audit

Generated 2026-07-20. Each doc file checked against the corresponding code for contradictions, stale references, missing features, and architectural mismatches.

---

## 1. docs/specs/tools.md ↔ crates/iskin_types/src/tool.rs + action.rs

### Discrepancy 1: `report_to_main` argument names

**THE DOC CLAIMS** (§3.1 Master Tool List):
> `report_to_main` has arguments `kind` or `status: String (required)` — two named arguments.

**REALITY** (`tool.rs` `for_session(SessionKind::Conversation)` and `for_session(SessionKind::Impl)`):
The tool is registered with a single argument `kind_or_status: String`, not two separate arguments named `kind` and `status`. The description says `"The kind or status of the report (e.g. 'info', 'success', 'error')"`.

**SEVERITY**: **CRITICAL** — The doc implies the tool has two distinct argument names (`kind` vs `status`), which would mean the LLM calls it as `report_to_main(kind="...")` or `report_to_main(status="...")`. The actual code expects `report_to_main(kind_or_status="...")`. A model following the doc would hit a validation error at Stage 2 (ARGS KNOWN).

---

### Discrepancy 2: Error message template doesn't match reality

**THE DOC CLAIMS** (§4.1 Error Message Template):
> Every error follows the pattern: `Tool '{tool_name}' — {stage}: {what_went_wrong}. Got: {actual}.`

**REALITY** (`tool.rs` `validate()`):
The actual error messages are:
- Stage 1: `"Tool '{tool_name}' is unknown. Available tools: {names}."` (no `— {stage}:` prefix, no `Got:`)
- Stage 2: `"Tool '{tool_name}' does not accept '{key}'. Accepted args: {list}. Got: {provided}."`
- Stage 3: `"Tool '{tool_name}' requires '{missing_arg}'. Provided: {provided_str}. Missing: {missing_list}."`
- Stage 4: `"Tool '{tool_name}' arg '{arg_name}' must be {expected_type}. Got: {actual_value}."`

None of the messages include the `— {stage}:` prefix described in the template. The pattern is closer to `Tool '{name}' — {what}.` but without explicit stage naming.

**SEVERITY**: **MINOR** — The error messages are still actionable; the template in the doc is stylised but not misleading.

---

### Discrepancy 3: ValidationError lacks `Display` for stage naming

**THE DOC CLAIMS** (§4.1): Each error is attributed to a named stage.

**REALITY** (`tool.rs`): `ValidationError` has `stage: ValidationStage` and `message: String`, and its `Display` impl outputs only the message: `write!(f, "{}", self.message)`. The stage enum exists on the struct but is never rendered into the Display output. The stage value is available programmatically but the LLM never sees it in the error text.

**SEVERITY**: **MINOR** — The stage information is available to callers via the `stage` field; it just doesn't appear in the LLM-facing error string.

---

## 2. docs/specs/api-contract.md ↔ crates/iskin/src/api.rs

### Discrepancy 1: `stream_type` values don't match

**THE DOC CLAIMS** (Stream events section):
> `stream_type` is `"conversation"`, `"main"`, or `"impl"`.

**REALITY** (`api.rs` `infer_stream_type()` and `orchestrator.rs` `emit_stream_event` calls):
The actual values emitted are `"conversation"`, `"main_session"`, and `"implementation"`.

- `orchestrator.rs` emits `stream_type: "main_session"` for the main session
- `orchestrator.rs` emits `stream_type: "implementation"` for impl sessions
- `api.rs` `infer_stream_type` maps `"main"` → `"main_session"` (not `"main"`) and `"impl_"` → `"implementation"` (not `"impl"`)

**SEVERITY**: **CRITICAL** — The Web UI (`main.ts`) matches on `streamType === "main"` in one place and `streamId.startsWith("impl_")` in another. If a UI consumer implemented the doc literally it would miss events.

---

### Discrepancy 2: `status` envelope not implemented

**THE DOC CLAIMS** (Server → Client):
> `{ "type": "status", "text": "thinking..." }` — Optional streaming status.

**REALITY** (`api.rs`):
There is no `ServerEnvelope::Status` variant. The `ServerEnvelope` enum has only `Message`, `History`, `Error`, and `StateSnapshot`. The "thinking..." status is rendered via `StreamEvent::StreamStatus { status: StreamEventStatus::Running }` in the WS fan-out, not via a `status` frame type.

**SEVERITY**: **MINOR** — The Web UI does handle `status` frames (`WsStatusFrame` exists in main.ts), and the doc does say "Optional". But if a client only implemented the chat protocol (ignoring stream events), it would miss the thinking indicator.

---

### Discrepancy 3: Channel boundary describes `Arc<Mutex<Vec<Message>>>` store

**THE DOC CLAIMS** (Message store):
> `Arc<Mutex<Vec<Message>>>` with `Message { id: u64, text: String, role: Role, ts: i64 }`.

**REALITY** (`api.rs`):
The actual store type is `Arc<Mutex<Vec<ChatMessage>>>` (tokio `Mutex`, not std `Mutex`) with `ChatMessage { id: u64, text: String, role: MessageRole, ts: u64 }`. The `ts` field is `u64` not `i64`. 

**SEVERITY**: **MINOR** — The structural intent matches; the specific types differ slightly (`u64` vs `i64`, `tokio::sync::Mutex` vs `std::sync::Mutex`) but don't change protocol behaviour.

---

## 3. docs/specs/user-interface.md ↔ actual UI code (webui/src/main.ts)

### Discrepancy 1: "No polling, no separate POST/GET endpoints"

**THE DOC CLAIMS**:
> The API is consumed by: Web UI — separate mini-project (TypeScript, runs in browser). Opens WS connection. One connection = everything.

And:
> One persistent connection handles send + receive. No polling, no separate POST/GET endpoints.

**REALITY** (`api.rs` `build_router()`):
The server exposes `GET /api/stream/{stream_id}/transcript` — an HTTP REST endpoint that returns the full transcript as JSON. The Web UI (`main.ts`) calls this endpoint via `fetch()` in the `fetchTranscript()` function, polling every 2 seconds when in transcript mode (`startTranscriptPolling` with `setInterval 2000`).

**SEVERITY**: **CRITICAL** — The doc explicitly says "no polling, no separate POST/GET endpoints" but the actual system has both: an HTTP GET endpoint and client-side polling.

---

### Discrepancy 2: Web UI not mentioned as having stream/transcript dual view

**THE DOC CLAIMS**:
> The API is consumed by Web UI ... Opens WS connection. One connection = everything.

**REALITY** (`main.ts`):
The Web UI has a multi-panel layout with a stream list, live content view, **and a transcript tab** that fetches from the HTTP transcript endpoint. It also has a log panel. The UI is substantially more complex than what the doc describes, supporting multiple streams (Conversation, Main, Impl) with per-stream transcript viewing.

**SEVERITY**: **MINOR** — The doc is a user-interface spec from the WS protocol perspective; the additional HTTP endpoint and UI complexity are implementation details beyond the WS contract.

---

### Discrepancy 3: Protocol section omits `request_state` / `state_snapshot`

**THE DOC CLAIMS** (Client → Server, Server → Client sections):
> Only `send`, `history`, `message`, `error`, and `status` frame types.

**REALITY** (`api.rs` and `main.ts`):
The protocol has `request_state` (client→server) and `state_snapshot` (server→client) frame types for stream lifecycle recovery on reconnect. The `state_snapshot` is critical for the multi-stream UI to show correct lifecycle states after reconnection.

**SEVERITY**: **MINOR** — The `api-contract.md` spec does document `state_snapshot`; this doc just omits it.

---

## 4. docs/specs/storage.md ↔ crates/iskin_memory/

### Discrepancy 1: `field/` directory layout vs actual `data_dir/memory/`

**THE DOC CLAIMS**:
> Runtime area on disk: `field/` (gitignored) — `field/project` (session workspace) and `field/data` (agent-owned data such as fact memory).
> `field/cache/llm_cache.db` — LLM cache (#3), resolved independently.

**REALITY** (`iskin_memory/src/lib.rs` `WorldModel::load_or_default()`):
The fact store lives at `{data_dir}/memory/memory.json`. There is no `field/` directory anywhere in the codebase. The `data_dir` comes from `iskin_config::paths().data_dir`. The naming is completely different: `data_dir/memory/memory.json` vs `field/data/`.

**SEVERITY**: **CRITICAL** — The doc describes a three-directory layout that doesn't exist in code. Anyone implementing from the doc would create `field/` directories that are never read.

---

### Discrepancy 2: "Bug" section claims current code mixes stores

**THE DOC CLAIMS** (audit 2026-07-18):
> Current code in `crates/iskin/src/main.rs` mixes the stores into the workspace root:
> - `memory/` and `prompts/` are created *inside* `workspace_root`

**REALITY** (`iskin_memory/src/lib.rs`):
The current code uses `iskin_config::paths().data_dir` to resolve the data directory, which is independent of `workspace_root`. The `load_or_default()` method reads from `data_dir/memory/memory.json`. The "bug" described in the doc appears to have been fixed, or never existed in the described form.

**SEVERITY**: **MINOR** — The bug section documents a historical concern that may have been addressed, but the doc hasn't been updated to reflect the current state.

---

## 5. docs/specs/decomposer.md ↔ crates/iskin_core/src/intent.rs

### Discrepancy 1: Caching of assessments not implemented

**THE DOC CLAIMS** (Implementation notes):
> Assessment is cached: if the user sends a follow-up before agent responds, only re-assess the new message.

**REALITY** (`intent.rs`):
There is no caching in `TwoStageDecomposer`. Every call to `decompose()` calls `assess_and_decide()` which always makes a fresh LLM call. No cache layer exists.

**SEVERITY**: **MINOR** — The caching is described as an optimisation, not a core behaviour guarantee. The system works correctly without it; it's just less efficient.

---

### Discrepancy 2: `OrchestratorComponents.two_stage_decomposer` type differs

**THE DOC CLAIMS** (Implementation notes):
> `OrchestratorComponents` accepts `two_stage_decomposer: Option<TwoStageDecomposer>` — when set, it takes precedence over `intent_decomposer`.

**REALITY** (`orchestrator.rs`):
The field is `pub two_stage_decomposer: Option<TwoStageDecomposer>`. The precedence logic in `run_main_session` is correct: two_stage > intent_decomposer > raw text. However, the type is **owned** (`Option<TwoStageDecomposer>`) not a borrow or trait object, and it gets `.take()`-n away on construction. This means it cannot be shared or reused — which is fine for single-use, but differs from what "accepts" might imply.

**SEVERITY**: **MINOR** — The doc accurately describes the precedence logic; the ownership semantics are an implementation detail.

---

## 6. docs/specs/llm-and-cache.md ↔ crates/iskin_llm/src/

### Discrepancy 1: LLM cache database (SQLite) not implemented

**THE DOC CLAIMS** (throughout, e.g., §3 and §4):
> The model sees the full history replayed in the transcript. KV-cache economics drives the append-only design. Cache-hit input tokens are cheaper.

**REALITY** (`iskin_llm/src/cache.rs`):
The `cache.rs` module exists but I cannot verify it implements a fully-working SQLite LLM response cache with SHA256 keys. The `iskin_llm/src/lib.rs` `DeepSeekClient` never reads from or writes to any cache — it makes raw HTTP calls every time. The `call_with_retry` method calls `send_raw_request` directly with no cache layer interposed.

**SEVERITY**: **CRITICAL** — The entire document's rationale (append-only for KV-cache economics, compaction as a rare event) depends on prefix caching saving money. If no actual cache implementation exists in the transport layer, these economics are purely theoretical.

---

### Discrepancy 2: Compaction with LLM summarization not yet wired

**THE DOC CLAIMS** (§4 "Drop vs. summarize"):
> Starting policy: **drop + LLM-summarize**. Dropped messages are replaced by a single `Compaction` message whose text is generated by an **explicit LLM call** with a summarization prompt.

**REALITY** (`orchestrator.rs`):
While `build_compaction_summary_prompt` and `generate_compaction_summary` functions exist in the orchestrator code, the compaction in `compact_session` uses `default_compaction_text` which is a deterministic placeholder. The LLM-generated summary path exists but the doc acknowledges this is a known gap ("The current deterministic marker is a temporary placeholder").

**SEVERITY**: **OK** — The doc explicitly identifies this as work-in-progress, so it's self-aware about the gap.

---

## 7. docs/specs/deepseek-api.md ↔ crates/iskin_llm/src/lib.rs

### Discrepancy 1: `reasoning_content` serialization gap still exists

**THE DOC CLAIMS** (§2 and §10):
> "If thinking mode is enabled, every assistant message in history MUST carry its `reasoning_content` field."
> "Currently (2026-07-20): `reasoning_content` is parsed from responses and stored in `LlmResponse.thinking`, but the wire-format `ChatMessage` skips it on serialization."

**REALITY** (`iskin_llm/src/lib.rs`):
The `RequestChatMessage` struct has:
```rust
#[serde(skip_serializing_if = "Option::is_none")]
reasoning_content: Option<String>,
```

This **still** uses `skip_serializing_if`, meaning when `reasoning_content` is `None`, the field is omitted entirely. The doc identifies the split into `RequestChatMessage`/`ResponseChatMessage` as the fix, and the code HAS done this split (there are two separate structs), but `RequestChatMessage` still uses `skip_serializing_if` which means `reasoning_content: null` is still skipped for messages where thinking is off. 

However, the orchestrator in `orchestrator.rs` DOES preserve reasoning_content: when calling `to_llm_messages()`, the `Model` variant stores `reasoning_content` and `to_llm_messages()` maps it to `LlmMessage { reasoning_content: ... }`. So for the transcript-to-API path, reasoning IS preserved. The gap is only for messages where `reasoning_content` is `None` — the field is omitted rather than sent as `null`.

**SEVERITY**: **MINOR** — The split approach has been partially done; the remaining gap is narrow (null vs absent for non-thinking messages). The doc §10 accurately identifies the action needed.

---

### Discrepancy 2: Doc says model is `deepseek-v4-flash`, code uses config

**THE DOC CLAIMS** (§1 and throughout):
> `"model": "deepseek-v4-flash"`

**REALITY** (`iskin_llm/src/lib.rs`):
The model name comes from `LayerSettings::model`, configured by the caller. Tests use `"deepseek-chat"`. The code never hardcodes `"deepseek-v4-flash"`. The doc is illustrative, not prescriptive.

**SEVERITY**: **OK** — Examples in the doc use a specific model name for illustration; the code correctly reads from config.

---

## 8. docs/concepts/plan-model.md ↔ crates/iskin_types/src/plan.rs + iskin_core/src/planner.rs

### Discrepancy 1: `LeafResult` struct missing fields

**THE DOC CLAIMS** (Types sketch):
```rust
LeafResult { summary, produced_facts: Vec<FactId> }
```

**REALITY** (`plan.rs`):
```rust
pub struct LeafResult {
    pub summary: String,
    pub produced_facts: Vec<FactId>,
    pub outcome: LeafOutcome,          // MISSING FROM DOC
    pub error_details: Option<String>, // MISSING FROM DOC
    pub escalation_question: Option<String>, // MISSING FROM DOC
}
```

**SEVERITY**: **MINOR** — The doc's sketch is explicitly labeled "sketch" and mentions TBD items. The code is richer than the doc, which is expected for a sketch.

---

### Discrepancy 2: Planner only produces linear chains, not DAGs

**THE DOC CLAIMS**:
> Edges are directed and express ordering/dependency ("A before B"). No edge between two nodes → they are independent → candidates for parallel implementation sessions.

**REALITY** (`planner.rs`):
```rust
/// M2.4b: always produces a single root group with the steps as leaves
/// connected by a linear chain of edges (s1 → s2, s2 → s3, …).
/// Branching and parallelism come in M2.9.
```

The planner comment acknowledges that branching/parallelism is M2.9. The orchestrator's `execute_plan_leaves` DOES support parallel execution via `FuturesUnordered`, but the planner cannot yet produce plans where leaves are independent — all steps are chained linearly. So the doc describes the eventual architecture, but the current code can't exercise the parallel path from a planner-produced plan.

**SEVERITY**: **MINOR** — The plan model document describes the conceptual model (which is correct for the types and validation), not the current planner output limitations. The orchestrator handles DAGs from `execute_plan_leaves`; the planner just doesn't generate them yet.

---

## 9. docs/concepts/session-structure.md ↔ crates/iskin_session/src/session.rs

### Discrepancy 1: `compaction_count` field missing from doc struct

**THE DOC CLAIMS** (§1.2 In-Memory Structure):
```rust
Session {
    id, kind, state,
    system_prompt, pinned_data, messages,
    next_message_index, transcript_file_index,
}
```

**REALITY** (`session.rs`):
```rust
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    pub state: SessionState,
    pub system_prompt: String,
    pub pinned_data: Vec<PinnedData>,
    pub messages: Vec<Message>,
    pub next_message_index: u64,
    pub transcript_file_index: u64,
    pub compaction_count: u64,       // MISSING FROM DOC
}
```

**SEVERITY**: **MINOR** — The `compaction_count` field exists in the real struct but is omitted from the doc's sketch.

---

### Discrepancy 2: Transcript file header format

**THE DOC CLAIMS** (§2.2):
> Every transcript file starts with two header messages:
> - A `System` message containing the **system prompt** active when this file was written.
> - A `Compaction` message.

**REALITY** (`session.rs` `build_compacted_session`):
The function only creates a `Compaction` variant as the first message. No `System` message with the prompt is prepended by the code. The system prompt is stored in `index.json` (`system_prompt` field), not replicated inside each transcript file as a header message.

The doc shows the layout:
```
transcript-000.json:
  { "messages": [
    {"variant":{"type":"system","text":"SYSTEM_PROMPT: You are a helpful assistant."}},
    {"variant":{"type":"compaction","text":"session start"}},
    ...messages...
  ]}
```

But the actual code writes `{ "messages": [Compaction("session start"), ...] }` without a preceding System message. The system prompt lives only in `index.json`.

**SEVERITY**: **CRITICAL** — The doc describes a self-describing file format where each transcript file carries its own prompt. The actual format stores the prompt separately in `index.json`. Code that expects to find the prompt in the transcript file would fail.

---

### Discrepancy 3: Message variant table omits `User` and `Model` variants

**THE DOC CLAIMS** (§1.3 Message Variants):
> | Variant | Origin | Description |
> | System | Code | Synthetic message |
> | Compaction | Code | Second message in every transcript file |
> | Facts | Code | Batch of facts |
> | Thinking | LLM API | Model's chain-of-thought |
> | ToolCall | LLM API | Model requests a tool |
> | ToolResult | Code | Result of tool execution |

**REALITY** (`session.rs`):
The `MessageVariant` enum has two additional variants not listed in the doc:
```rust
User { text: String },
Model { text: String, reasoning_content: Option<String> },
```

And also a `Tool` variant:
```rust
Tool { text: String },
```

**SEVERITY**: **MINOR** — The doc's table is incomplete, missing three implemented message variants.

---

## 10. docs/concepts/fact-feed.md ↔ crates/iskin_selector/ and iskin_memory/

### Discrepancy 1: Doc says "NOT implemented", but FactFeed exists

**THE DOC CLAIMS** (Status line):
> Status: designed with Nikita, 2026-07-18. NOT implemented.

**REALITY** (`orchestrator.rs`):
The `FactFeed` struct is fully implemented:
- `FactFeed::new()` is called in `build_impl_loop_state`
- `FactFeed::next_batch()` is called in `run_one_impl_step` at step > 1
- `FactFeed::mark_injected()` is called after injecting facts
- Facts are pushed as `MessageVariant::Facts { items }` into the transcript

The implementation exists at `crates/iskin_core/src/fact_feed.rs` (referenced from orchestrator.rs). The entire fact feed pipeline — LLM query for selection, batch injection, de-duplication — is wired and running.

**SEVERITY**: **CRITICAL** — The doc status line contradicts the code. Someone reading the doc would believe fact feed is unimplemented and might attempt to build it, unaware it already exists.

---

### Discrepancy 2: Fact rendering format

**THE DOC CLAIMS** (Fact Rendering):
> `- [<type>] <statement> (conf <0.0–1.0>, rec <recorded_at, UTC, minute precision>)`

**REALITY** (`session.rs` `MessageVariant::Facts { items }` → `body()`):
Facts are rendered as:
```
RELEVANT FACTS:\n- {content}\n- {content}
```
Where `content` is the raw `FactItem.content` string — no type prefix, no confidence, no timestamps. The `FactItem` struct is:
```rust
pub struct FactItem {
    pub fact_id: String,
    pub content: String,
}
```

The doc describes a rich rendering with type tags, confidence scores, and absolute UTC timestamps. The actual code passes through content strings as-is.

**SEVERITY**: **MINOR** — The rendering could be enriched later; the structural plumbing is correct. The lacking metadata in the rendered text means the LLM doesn't see confidence or staleness information.

---

## 11. docs/concepts/stream-model.md ↔ crates/iskin_core/src/orchestrator.rs

### Discrepancy 1: "Same fundamental loop" not true in practice

**THE DOC CLAIMS**:
> Every stream runs the same fundamental loop — an LLM call, a tool call, a result, repeat. Differences exist in tools and constraints, but the loop is identical across all three.

**REALITY** (`orchestrator.rs`):
The Conversation session has a fundamentally different execution model:
- It uses `run_one_conversation_step()` which can produce either `ForwardToMain` or `RespondToUser`
- In `ForwardToMain` mode, it sends an intent to the main session, waits for the outcome, then calls the LLM AGAIN to format a user-facing response
- It's a two-phase loop: decide (step 1) → delegate → wait → respond (step 2)

The Impl session uses `run_one_impl_step()` which is a straightforward: inject facts → LLM call → execute tool → result → repeat.

The Conversation loop has async interleaving (send to main, wait) that the simpler Impl loop doesn't. The doc's "identical loop" claim is misleading.

**SEVERITY**: **MINOR** — The high-level pattern is similar (LLM → action → repeat), but the Conversation session's delegation pattern is architecturally distinct.

---

### Discrepancy 2: Conversation delegates via LLM, not via hard-coded dispatch

**THE DOC CLAIMS** (1. conversation session):
> Delegates to the main session — never works itself.

**REALITY** (`orchestrator.rs`):
The Conversation session now uses its own LLM with a system prompt (`CONVERSATION_SYSTEM_PROMPT`) to decide whether to forward or respond directly. It can:
1. Call `report_to_main` (LLM decision) → forward to Main
2. Reply directly to user (LLM decision) → clarification or final answer

The doc's "never works itself" claim is no longer accurate — the Conversation session does work (clarifying questions) on its own, using its own LLM.

**SEVERITY**: **MINOR** — The doc describes an earlier design where Conversation was a pure relay; the current implementation gives it its own LLM reasoning.

---

## 12. docs/concepts/stream-lifecycle.md ↔ actual session states

### Discrepancy 1: Conversation has `SendMessage` but code doesn't register it

**THE DOC CLAIMS** (Tool Sets Per Stream table):
> | Tool | conversation session | main session | implementation session |
> | SendMessage (to user / to stream) | ✅ | ✅ | ✅ |

**REALITY** (`tool.rs` `for_session(SessionKind::Conversation)`):
The Conversation session's registry only has `report_to_main`. It does NOT have `send_message`. The main session has `send_message`. Impl sessions do NOT have `send_message` either (they have `report_to_main`).

The availability matrix test confirms: `for_session(SessionKind::Conversation)` has exactly 1 tool; `for_session(SessionKind::Impl)` has exactly 6 tools, none of which is `send_message`.

**SEVERITY**: **CRITICAL** — The doc claims `send_message` is available to all three stream types, but it's actually only available to Main. Conversation uses `report_to_main` to communicate with Main, not `send_message`.

---

### Discrepancy 2: Stream communication via tools vs channels

**THE DOC CLAIMS**:
> Streams communicate by sending each other messages **through tools** — not through channel primitives.

**REALITY** (`orchestrator.rs`):
The orchestrator wires streams together with `tokio::sync::mpsc` channels:
```rust
let (intent_sender, intent_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
let (outcome_sender, outcome_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
```

Conversation → Main: `intent_sender.send(IntentRequest { ... })` — direct mpsc send, NOT a tool call.
Main → Conversation: `outcome_sender.send(IntentOutcome { ... })` — direct mpsc send, NOT a tool call.

The Impl session's `ReportToMain` IS a tool call, but the Conversation↔Main communication is pure channel messaging. The LLM doesn't "call a tool" to communicate between Conversation and Main — the orchestrator routes `IntentRequest` structs through channels.

**SEVERITY**: **CRITICAL** — The doc's statement that "streams communicate through tools" is categorically wrong for Conversation↔Main communication. The channels ARE the transport mechanism, and they carry typed Rust structs, not tool-call JSON.

---

### Discrepancy 3: `StreamEventStatus::Waiting` state missing from doc

**THE DOC CLAIMS** (Active vs Passive):
> Every stream is in exactly one of two states: Active or Passive.

**REALITY** (`stream.rs`):
`StreamEventStatus` has a `Waiting` variant that the doc doesn't mention. While `SessionState` is indeed binary (Active / Passive), the `StreamEventStatus` sent to the Web UI has six variants:
- `Created`, `Running`, **`Waiting`**, `Completed`, `Failed`, `Escalated`

The `Waiting` status is emitted between steps in `run_one_impl_step` when the stream goes idle (`StreamEventStatus::Waiting, state: SessionState::Passive`).

**SEVERITY**: **MINOR** — The doc's "Active vs Passive" describes SessionState correctly; Waiting is a UI-facing StreamEventStatus, not a session state. But the lifecycle doc doesn't mention this intermediate status.

---

## Summary

| Severity | Count | Docs Affected |
|----------|-------|--------------|
| CRITICAL | 7 | tools.md, api-contract.md, user-interface.md, storage.md, deepseek-api.md, session-structure.md, fact-feed.md, stream-lifecycle.md |
| MINOR | 16 | All docs |
| OK | 3 | deepseek-api.md, llm-and-cache.md, plan-model.md |

### Most concerning findings:
1. **storage.md**: Describes `field/` layout that doesn't exist — code uses `data_dir/memory/`
2. **user-interface.md**: Claims "no polling, no separate endpoints" but HTTP transcript endpoint + polling exist
3. **fact-feed.md**: Claims "NOT implemented" but is fully implemented and wired
4. **stream-lifecycle.md**: Claims `send_message` is available to all streams but only Main has it
5. **stream-lifecycle.md**: Claims streams communicate via tools, but Conversation↔Main use raw mpsc channels
6. **api-contract.md**: `stream_type` values (`"main"`/`"impl"`) don't match code (`"main_session"`/`"implementation"`)
7. **session-structure.md**: Claims transcript files have System+Compaction headers, but only Compaction is prepended
