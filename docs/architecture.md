# IskIn Architecture — Component Map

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

**Design decision:** Engram for extraction speed and accuracy. Hindsight for belief modeling (what the agent thinks vs. what it knows).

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

**Design decision:** MemoryOS for speed (78ms queries). Vektori's 3-layer model for long-term structure (facts → patterns → raw).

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

**Design decision:** NEXUS for goal decomposition and stream dispatch.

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

**Design decision:** Hindsight for classification (facts vs. beliefs), CTE dream cycles for consolidation.

---

## Supporting Layers

### Semantic Layer — SUBIT-64
64 archetypal states for structuring LLM reasoning before it reaches the LLM. MIST engine for structured thinking. Reduces LLM ambiguity by pre-classifying the cognitive context.

### State Machine — Agento
Intent-based routing: each state = specific intent with its own prompt, context, tools, and LLM settings. The agent doesn't "figure out" what state it's in — the state machine determines it.

### Runtime — LangGraph
Stateful multi-actor graph framework. Checkpointing, human-in-the-loop, parallel execution. The orchestration backbone.

---

## Assembly Strategy

```
Runtime & Orchestration:  LangGraph
                          ├── State Machine: Agento
                          ├── Goal Decomposer: NEXUS
                          └── Stream Spawner: NEXUS

Cognitive Pipeline:       Input → Engram/Hindsight → MemoryOS/Khora → SUBIT-64 → LLM
                          Output → LLM → Hindsight (classify) → MemoryOS (store)

Monitoring:               Per-stream LLM monitor (merge/continue/kill)

Consolidation:            CTE dream cycles (SWS/REM/Consolidation)
```

## Component Map

| Layer | Primary | Backup/Alternative |
|---|---|---|
| Fact Extraction | Engram (speed, accuracy) | Hindsight (belief modeling) |
| World Model | MemoryOS (78ms, Ebbinghaus) | Vektori (3-layer, SQLite→scale) |
| Memory Retrieval | Push-based (graph + semantic) | — |
| LLM Interface | Typed state transition | — |
| Parallel Streams | NEXUS (Chief of Staff) | OpenSwarm |
| Stream Monitor | Custom LLM call (lightweight) | — |
| Memory Recording | Hindsight (classify) + CTE (consolidate) | nram |
| Semantic Layer | SUBIT-64 (MIST engine) | — |
| State Machine | Agento (intent routing) | Custom FSM |
| Runtime | LangGraph | Custom graph executor |
