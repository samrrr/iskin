# IskIn Architecture — Component Map

**Language: Rust.** The project is implemented in pure Rust — no Python sidecars, no external orchestration frameworks. Existing projects listed below (Engram, MemoryOS, NEXUS, Hindsight, etc.) are **idea and schema references only**; their code is not used.

**Runtime shape: three stream types.** Internally IskIn runs as several streams — a **Conversation stream** (user dialog, delegates only), a **Main thinking stream** (plans and orchestrates, never touches the filesystem), and **Impl streams** (workers that execute plan leaves with pinned context). For the full stream model, responsibilities, and flow examples read [`concepts/stream-model.md`](concepts/stream-model.md).

## The 7-Layer Cognitive Architecture

Each layer is a designed system component. The LLM is not the architecture — it executes within it.

---

## Layer 1: Ingress — Messages → Facts

**What:** Raw input (user message, tool result, API response, LLM output) is parsed into structured facts. Chat transcript is ephemeral; facts persist.

**Fact dimensions:**
- **Entities:** what is this about? (user, file, server, task)
- **Epistemic type:** world fact, personal experience, opinion, observation, instruction
- **Temporal binding:** when was this true? from when to when?
- **Source:** where did this come from? (user said, LLM inferred, tool returned)
- **Confidence:** 0.0–1.0, how sure are we?

**Existing projects:**
| Project | Key Metric | Note |
|---|---|---|
| **Engram** | 95.8% LongMemEval | 5-dimension extraction, 4 Qdrant collections, #1 in fact accuracy |
| **Hindsight** | 91.4% LongMemEval | Fact-belief separation, confidence scoring, temporal entity graphs |
| **OpenClaw Supermemory** | — | Atomic facts, relational versioning, machine-time queries |

**Design decision:** own Rust implementation. Borrow Engram's 5-dimension extraction schema and Hindsight's fact-belief separation (what the agent thinks vs. what it knows).

---

## Layer 2: World Model / Belief State

**What:** A structured, queryable model of everything the agent knows. Not a text blob — a graph of entities with properties, relations, and temporal decay.

**Properties:**
- **Entities** with typed attributes (user.location = Saint Petersburg, confidence = 1.0)
- **Relations** between entities (user → owns → server a523640131)
- **Temporal decay** (Ebbinghaus curve: facts fade, must be refreshed)
- **Contradiction resolution** (new fact contradicts old → flag, don't silently overwrite)
- **Versioned** (query "as of March 1" returns the state at that time)

**Existing projects:**
| Project | Key Feature | Query Speed |
|---|---|---|
| **MemoryOS** | Ebbinghaus decay, temporal knowledge graph, hybrid vector search | 78ms |
| **Khora** | Vector + graph (Cypher) + BM25 + temporal context, multi-hop reasoning | — |
| **Vektori** | 3-layer: Facts (L0) → Episodes (L1) → Sentences (L2), SQLite→Postgres/Neo4j/Qdrant | — |
| **nram** | 4 memory types (conversation, corpus, procedural rules, persona), dream-cycle consolidation | — |

**Design decision:** own Rust store (JSON on disk, behind a `FactStore` trait). Borrow MemoryOS's Ebbinghaus decay + temporal graph and Vektori's 3-layer model (facts → patterns → raw).

---

## Layer 3: Push-Based Memory Retrieval

**What:** The system determines what facts are relevant to the current goal and provides them. The LLM does not search memory — memory is injected into its input.

**Why push, not pull:**
- LLM doesn't know what it doesn't know
- LLM retrieval queries are lossy (wrong query → irrelevant context)
- Push guarantees the right context reaches the right reasoning stream

**Implementation:**
1. Goal decomposition produces sub-goals with context needs
2. Semantic search + graph traversal selects relevant facts
3. Facts are assembled into structured context blocks per reasoning stream
4. Each stream gets exactly what it needs, nothing it doesn't

**Key insight:** This is the polar opposite of RAG. RAG = LLM asks a question, system retrieves. Push = system knows the goal, system retrieves, LLM receives.

---

## Layer 4: LLM as a State Transition Function

**What:** The LLM receives: (relevant facts, current goal, available actions). It outputs: (chosen action, expected new state). It does not chat.

**Input structure (typed, not prose):**
```
Current goal: "Fix build error in iskin-core"
Relevant facts:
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
- Expected new state enables verification (Layer 6)

---

## Layer 5: Parallel Reasoning Streams

**Implemented as the Conversation/Main/Impl stream model — see [`concepts/stream-model.md`](concepts/stream-model.md) for details.**

**What:** Multiple LLM calls run in parallel on different sub-tasks. Each stream has its own context, sub-goal, and state.

**Orchestration:**
| Component | Role |
|---|---|
| **Goal Decomposer** | Breaks main goal into sub-goals, identifies dependencies |
| **Stream Spawner** | Creates isolated reasoning streams with per-stream context |
| **Context Assembler** (Layer 3) | Selects and injects relevant facts into each stream |

**Existing projects:**
| Project | Key Feature |
|---|---|
| **NEXUS** | Chief of Staff pattern, 40-60% timeline compression via parallelism |
| **OpenSwarm** | Local orchestrator for agent swarms, monitoring + coordination |

**Design decision:** own tokio-based orchestrator (tasks + channels). Borrow NEXUS's Chief-of-Staff pattern for goal decomposition and stream dispatch.

---

## Layer 6: Monitor LLMs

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

## Layer 7: Memory Recording Layer

**What:** After every action+result pair, a separate LLM call evaluates: "Is there anything worth remembering long-term?"

**Recording decisions:**
- **Fact:** user changed their location from Moscow to Saint Petersburg → update world model
- **Pattern:** this is the 3rd time `unwrap()` on `Option<Config>` has crashed → store procedural rule: "always use `context()` before `unwrap()` on Config"
- **Failure:** agent tried to read a file that doesn't exist → store: "don't try paths without checking first"
- **Nothing:** this action was routine → discard

**Memory classification:**
| Type | Example | Decay |
|---|---|---|
| World facts | "Nikita lives in Saint Petersburg" | Slow (months) |
| Personal experience | "Last build failed on missing import" | Fast (days) |
| Procedural rules | "Before reading a file, verify it exists" | Medium (learned, reinforced) |
| Beliefs/opinions | "DeepSeek V4 is better than Flash for code" | Medium (updated with evidence) |

**Existing projects:**
| Project | Key Feature |
|---|---|
| **Hindsight** | Fact-belief separation, 4 logical networks (world, experience, entities, beliefs) |
| **nram** | Dream-cycle consolidation while idle |
| **Evolving Memory (CTE)** | SWS/REM/Consolidation cycles, procedural memory formation |

**Design decision:** own Rust implementation. Borrow Hindsight's classification scheme (facts vs. beliefs) and CTE's dream-cycle consolidation model.

---

## Supporting Layers

### Semantic Layer
64 archetypal states for structuring LLM reasoning before it reaches the LLM (idea from SUBIT-64/MIST). Reduces LLM ambiguity by pre-classifying the cognitive context.

### State Machine
Intent-based routing (idea from Agento): each state = specific intent with its own prompt, context, tools, and LLM settings. The agent doesn't "figure out" what state it's in — the state machine determines it. Implemented as Rust enums + match dispatch.

### Runtime
Custom Rust runtime on **tokio**: async tasks for reasoning streams, channels for stream↔monitor communication, checkpointing via the world-model store.

---

## Rust Stack

| Concern | Crate |
|---|---|
| Async runtime, parallel streams | `tokio` |
| Typed transitions, serialization | `serde` + `serde_json` |
| Fact store | JSON via `serde_json` (behind `FactStore` trait; swappable later if scale demands) |
| LLM API (DeepSeek) | `reqwest` |
| Full-text / BM25 | `tantivy` |
| Entity graph | `petgraph` |
| Local embeddings (BGE-M3 GGUF) | llama-cpp bindings |

## Workspace Layout (cargo workspace, 14 crates)

Crate names use underscores everywhere (`Cargo.toml`, directory, code) — no dash/underscore conversion.

| Crate | Role | Layers |
|---|---|---|
| `iskin_types` | Shared vocabulary: `Fact`, `Entity`, `Goal`, `Action`, `Transition`, `StreamState`; traits: `FactStore`, `LlmCaller`, `Environment`, `ToolExecutor`, `Selector`. Zero IO, zero logic. | all |
| `iskin_memory` | Fact database: world model, JSON storage on disk, temporal decay, contradiction resolution, versioning, entity graph, consolidation (dream cycles) | L2 |
| `iskin_selector` | Memory read path: push-based context assembly per goal (semantic + graph + BM25) | L3 |
| `iskin_recorder` | Memory write path: after each action+result decides what to remember, classifies (fact/experience/rule/belief), writes to `iskin_memory` | L7 |
| `iskin_ingress` | Input → facts: messages, tool results, LLM output parsed into structured facts | L1 |
| `iskin_llm` | LLM caller: DeepSeek client, prompt templates, typed-response parsing, retry/timeout. Pure transport — doesn't know why it's called. | L4 interface |
| `iskin_env` | Environment representative (observation only): files, system, installed programs, running processes. Read-only, produces facts about the environment. | env facts |
| `iskin_tools` | Action executor (mutations): read/write files, run commands, network. Receives `Action`, returns result. All world-mutating code and its safety policy live here. | actions |
| `iskin_session` | Session model: `Session`, `Message`, `MessageVariant`, `Transcript`, multi-file rotation, compaction, `AutoSaveTranscript`, `SessionRegistry` | M3 |
| `iskin_prompts` | System prompts: loaded from `.md` files in `prompts/` directory, served to sessions via `SystemPrompts` struct | M3 |
| `iskin_config` | Configuration: CLI args, workspace/config resolution, limits | infra |
| `iskin_logger` | Structured logging: file + stderr, `iskin_logger::log!()` macro | infra |
| `iskin_core` | Assembler: main loop, state machine, goal decomposition, parallel stream spawning, monitors, expected-vs-actual state verification. Wires everything through `iskin_types` traits. | L5 + L6 + frame |
| `iskin` (bin) | Thin entry: config, CLI, starts `iskin_core` | — |

**Boundary rule:** `iskin_env` observes, `iskin_tools` acts. `iskin_llm` doesn't know about facts (transport only), `iskin_memory` doesn't know about the LLM (storage only). All knowledge of the whole lives in `iskin_core`.

**Dependencies (strictly downward, no cycles):**
- `iskin` → `iskin_core`
- `iskin_core` → `iskin_ingress`, `iskin_selector`, `iskin_recorder`, `iskin_env`, `iskin_tools`, `iskin_llm`, `iskin_memory`
- `iskin_ingress`, `iskin_recorder` → `iskin_llm`, `iskin_memory`
- `iskin_selector` → `iskin_memory`
- `iskin_env`, `iskin_tools` → `iskin_types` only
- everything → `iskin_types`

**Type placement rule:** a type or trait used by more than one crate lives in `iskin_types`; a type used by one crate stays private to that crate. No re-exports (`pub use iskin_types::...` from other crates is forbidden) — every shared type has exactly one canonical import path.

**Split rule:** a module graduates to its own crate only when it has a stable trait boundary and more than one consumer.

## Build Order — Vertical Slice

Milestone 1: **single stream, no parallelism, no monitors** — message → facts (L1) → store (L2) → push context (L3) → typed transition (L4) → action → memory recording (L7). This validates the core hypothesis (agent without chat history) with minimal code. L5–L6 are added once the single stream works.

## Component Map

| Layer | Implementation | Idea source |
|---|---|---|
| Fact Extraction | `iskin_ingress` (LLM-based extraction via `iskin_llm`) | Engram (5-dimension schema), Hindsight |
| World Model | `iskin_memory`, JSON (serde_json) + petgraph | MemoryOS (Ebbinghaus), Vektori (3-layer) |
| Memory Retrieval | `iskin_selector`, push-based (graph + semantic) | — |
| LLM Interface | `iskin_llm`, typed state transition (serde) | — |
| Environment Observation | `iskin_env`, read-only facts | — |
| Action Execution | `iskin_tools`, mutations + safety policy | — |
| Parallel Streams | `iskin_core`, tokio tasks | NEXUS (Chief of Staff) |
| Stream Monitor | `iskin_core`, lightweight LLM call | — |
| Memory Recording | `iskin_recorder` | Hindsight (classify), CTE (consolidate) |
| Semantic Layer | pre-classification before LLM input | SUBIT-64 (MIST) |
| State Machine | `iskin_core`, Rust enums + match dispatch | Agento (intent routing) |
| Runtime | custom, tokio | — |
