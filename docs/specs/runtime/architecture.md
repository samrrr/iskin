# IskIn Architecture — Component Map

**Language: Rust.** The project is implemented in pure Rust — no Python sidecars, no external orchestration frameworks.

**Runtime shape: three stream types.** Internally IskIn runs as several streams — a **Conversation stream** (user dialog, delegates only), a **Main thinking stream** (plans and orchestrates, never touches the filesystem), and **Impl streams** (workers that execute plan leaves with pinned context). For the full stream model, responsibilities, and flow examples read [`concepts/stream-model.md`](concepts/stream-model.md).

## Architecture

The LLM is not the architecture — it executes within it. Transcripts are the working memory.

### LLM as a State Transition Function

**What:** The LLM receives: (transcript, current goal, available actions). It outputs: (chosen action, expected new state). It does not chat.

**Input structure (typed, not prose):**
```
Current goal: "Fix build error in iskin-core"
Transcript context:
  - build.rs line 42 fails with "expected type Foo, found Bar"
  - Foo was renamed to Baz in commit abc123
  - File changed: src/types.rs
Available actions: [read_file, edit_file, exec_command, ...]
```

**Output structure (typed):**
```
Action: read_file
Target: src/types.rs, line 40-45
Expected new state: build.rs shows the mismatch between old type name and new definition
```

**Why this is simpler than chat:**
- No "please help me" / "sure let me look into that" noise
- Structured input means LLM doesn't waste tokens parsing history
- Expected new state enables verification

### Parallel Reasoning Streams

**Implemented as the Conversation/Main/Impl stream model — see [`concepts/stream-model.md`](concepts/stream-model.md) for details.**

**What:** Multiple LLM calls run in parallel on different sub-tasks. Each stream has its own context, sub-goal, and state.

**Orchestration:**
| Component | Role |
|---|---|
| **Goal Decomposer** | Breaks main goal into sub-goals, identifies dependencies |
| **Stream Spawner** | Creates isolated reasoning streams with per-stream context |

**Existing projects:**
| Project | Key Feature |
|---|---|
| **NEXUS** | Chief of Staff pattern, 40-60% timeline compression via parallelism |
| **OpenSwarm** | Local orchestrator for agent swarms, monitoring + coordination |

**Design decision:** own tokio-based orchestrator (tasks + channels). Borrow NEXUS's Chief-of-Staff pattern for goal decomposition and stream dispatch.

### Monitor LLMs

**What:** Separate LLM calls watch each reasoning stream. They receive stream state and decide: merge, continue, or kill.

**Monitor decisions:**
- **Merge:** stream produced a useful result → integrate into main state
- **Continue:** stream is progressing, no issues → let it run
- **Kill:** stream is stuck, looping, hallucinating, or diverged → terminate, log why

**Monitor input:**
```
Stream ID: stream_3
Sub-goal: "Find all references to deprecated function do_thing()"
Current state: 2 files scanned, 0 references found, scanning 3rd file
Last 3 actions: read_file(x), read_file(y), read_file(z)
Time elapsed: 12s
```

**Monitor output:**
```
Decision: Continue
Reason: Consistent progress pattern. All actions are read-only, relevant to goal.
```

**Key insight:** The monitor is a lightweight LLM call — it doesn't do the work, it evaluates whether the work is going anywhere.

---

## Supporting Layers

### State Machine
Intent-based routing (idea from Agento): each state = specific intent with its own prompt, context, tools, and LLM settings. The agent doesn't "figure out" what state it's in — the state machine determines it. Implemented as Rust enums + match dispatch.

### Runtime
Custom Rust runtime on **tokio**: async tasks for reasoning streams, channels for stream↔monitor communication.

---

## Rust Stack

| Concern | Crate |
|---|---|
| Async runtime, parallel streams | `tokio` |
| Typed transitions, serialization | `serde` + `serde_json` |
| LLM API (DeepSeek) | `reqwest` |

## Workspace Layout (cargo workspace)

Crate names use underscores everywhere (`Cargo.toml`, directory, code) — no dash/underscore conversion.

| Crate | Role |
|---|---|
| `iskin_types` | Shared vocabulary: `Action`, `Transition`, `StreamState`; traits: `LlmCaller`, `Environment`, `ToolExecutor`. Zero IO, zero logic. |
| `iskin_llm` | LLM caller: DeepSeek client, prompt templates, typed-response parsing, retry/timeout. Pure transport — doesn't know why it's called. |
| `iskin_env` | Environment representative (observation only): files, system, installed programs, running processes. Read-only. |
| `iskin_tools` | Action executor (mutations): read/write files, run commands, network. Receives `Action`, returns result. All world-mutating code and its safety policy live here. |
| `iskin_session` | Session model: `Session`, `Message`, `MessageVariant`, `Transcript`, multi-file rotation, compaction, `AutoSaveTranscript`, `SessionRegistry` |
| `iskin_prompts` | System prompts: stored in repo `prompts/`, copied to `bin/prompts/` during build; loaded by sessions via `SystemPrompts` struct |
| `iskin_config` | Configuration: reads `bin/folders-config.json`, resolves storage and workspace paths |
| `iskin_logger` | Structured logging: file + stderr, `iskin_logger::log!()` macro |
| `iskin_core` | Assembler: main loop, state machine, goal decomposition, parallel stream spawning, monitors, expected-vs-actual state verification. Wires everything through `iskin_types` traits. |
| `iskin` (bin) | Thin entry: config, CLI, starts `iskin_core` |

**Boundary rule:** `iskin_env` observes, `iskin_tools` acts. `iskin_llm` doesn't know about project structure (transport only). All knowledge of the whole lives in `iskin_core`.

**Dependencies (strictly downward, no cycles):**
- `iskin` → `iskin_core`
- `iskin_core` → `iskin_env`, `iskin_tools`, `iskin_llm`, `iskin_session`, `iskin_prompts`
- `iskin_env`, `iskin_tools` → `iskin_config`, `iskin_types`
- `iskin_session` → `iskin_types`
- `iskin_config` → `iskin_types`
- `iskin_llm` → `iskin_types`
- everything → `iskin_types`

**Type placement rule:** a type or trait used by more than one crate lives in `iskin_types`; a type used by one crate stays private to that crate. No re-exports (`pub use iskin_types::...` from other crates is forbidden) — every shared type has exactly one canonical import path.

**Split rule:** a module graduates to its own crate only when it has a stable trait boundary and more than one consumer.

## Build Order

Milestone 1: **single stream, no parallelism, no monitors** — transcript → typed transition → action. This validates the core hypothesis with minimal code. Parallel streams and monitors are added once the single stream works.

## Component Map

| Component | Implementation | Idea source |
|---|---|---|
| LLM Interface | `iskin_llm`, typed state transition (serde) | — |
| Environment Observation | `iskin_env`, read-only | — |
| Action Execution | `iskin_tools`, mutations + safety policy | — |
| Parallel Streams | `iskin_core`, tokio tasks | NEXUS (Chief of Staff) |
| Stream Monitor | `iskin_core`, lightweight LLM call | — |
| State Machine | `iskin_core`, Rust enums + match dispatch | Agento (intent routing) |
| Runtime | custom, tokio | — |
