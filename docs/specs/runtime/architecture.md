# IskIn Architecture — Component Map

**Language: Rust.** The project is implemented in pure Rust — no Python
sidecars, no external orchestration frameworks.

**Runtime shape: session-based.** Internally IskIn runs as multiple
**sessions** — each with its own transcript, tools, and system prompt.
Session types are defined by planning stages, not by a fixed global list.
See [`session-model.md`](../../concepts/session-model.md).

## Architecture

The LLM is not the architecture — it executes within it. Transcripts are
the working memory.

### LLM as a State Transition Function

**What:** The LLM receives: (transcript, current goal, available actions).
It outputs: (chosen action, expected new state). It does not chat.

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
Expected new state: build.rs shows the mismatch
```

**Why this is simpler than chat:**
- No "please help me" / "sure let me look into that" noise
- Structured input means LLM doesn't waste tokens parsing history
- Expected new state enables verification

### Session-Based Execution

All work happens in **sessions** — self-contained data + runtime deps
(LLM caller, tools, callbacks). Sessions are created by planning stages
(0–5). A one-shot runner executes one LLM call + tool execution per step,
then the session goes idle. See [`session-structure.md`](../../concepts/session-structure.md).

The planning pipeline is defined in [`state/architecture.md`](../state/architecture.md):
- Stage 0: user-LLM dialogue → free-form plan
- Stage 1: parallel strategy generation, review, ranking
- Stage 2: code-level refinement into atomic items
- Stage 3: verification against actual code
- Stage 4: sequential execution of plan items
- Stage 5: cleanup — scan for LLM artifacts

## Supporting Layers

### State Machine

Intent-based routing: each state = specific intent with its own prompt,
context, tools, and LLM settings. Implemented as Rust enums + match dispatch.

### Runtime

Custom Rust runtime on **tokio**: each session runs a one-shot runner
spawned by `send_message`; no long-lived worker loops.

## Rust Stack

| Concern | Crate |
|---|---|
| Async runtime, parallel sessions | `tokio` |
| Typed transitions, serialization | `serde` + `serde_json` |
| LLM API (DeepSeek) | `reqwest` |

## Workspace Layout (cargo workspace)

Crate names use underscores everywhere.

| Crate | Role |
|---|---|
| `iskin_types` | Shared vocabulary: `LlmRequest`/`LlmResponse`/`LlmMessage`, `SessionState`, `StreamEvent`, tool types (`Tool`, `ToolRegistry`, `ToolHandler`); traits: `LlmCaller`, `Environment`. Zero IO, zero logic. |
| `iskin_llm` | LLM caller: DeepSeek client, streamed (SSE) transport with reassembly, retry/timeout. Pure transport. |
| `iskin_env` | Path confinement for the file tools: resolves a path against a root and rejects anything that escapes it. Read-only observation helpers. |
| `iskin_tools` | The LLM-facing tool catalog: one module per tool, definition + handler together. All world-mutating code lives in those handlers. |
| `iskin_session` | Self-contained `Session` (data + runtime deps), one-shot runner, `SessionMode`, `Message`/`MessageVariant`, compaction, `SessionRegistry` |
| `iskin_prompts` | System prompts: markdown templates embedded into the binary via `include_str!` (`crates/iskin_prompts/src/prompts/`) |
| `iskin_config` | Configuration: reads `bin/folders-config.json`, resolves storage and workspace paths |
| `iskin_logger` | Structured logging |
| `iskin_core` | Assembler: orchestrator, session spawning, planning pipeline entry points |
| `iskin` (bin) | Thin entry: config, CLI, starts `iskin_core` |

**Boundary rule:** `iskin_tools` is the only crate that touches the world;
`iskin_env` decides which paths it may touch. `iskin_llm` doesn't know about
project structure (transport only).

**Dependencies (strictly downward, no cycles):**
- `iskin` → `iskin_core`
- `iskin_core` → `iskin_tools`, `iskin_session`, `iskin_prompts`, `iskin_config`, `iskin_types`
- `iskin_tools` → `iskin_env`, `iskin_config`, `iskin_types`
- `iskin_env` → `iskin_config`, `iskin_types`
- `iskin_session` → `iskin_types`
- `iskin_config` → `iskin_types`
- `iskin_llm` → `iskin_types`
- everything → `iskin_types`

**Type placement rule:** a type or trait used by more than one crate
lives in `iskin_types`. No re-exports — one canonical import path per type.

**Split rule:** a module graduates to its own crate only when it has
a stable trait boundary and more than one consumer.
