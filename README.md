# IskIn — New-Generation AI Agent

> **For AI agents working on this project:** read [`AGENTS.md`](AGENTS.md) first.
> All agents must follow the rules defined there before making any changes.

A custom AI agent with a session-based architecture beyond the ReAct chat-loop paradigm.
Not "chat history + tools" — a system of many specialised reasoning sessions with typed state
transitions, multi-stage iterative planning, and transcript-based working memory.

**Language: pure Rust.** No Python sidecars, no external orchestration frameworks.

## Quick Start

```bash
# Build
cargo build --workspace

# Test (units + integration, no LLM)
cargo test --lib
cargo test -p iskin_executable -p iskin_logger

# See docs/testing.md for all three test types.

# Run (with a config)
cp config.user.example config.user
# edit config.user — add your DeepSeek API key
cargo run -- --workspace . --config config.user

# Static analysis (before push)
./scripts/check.sh
```

`check.sh` runs: `cargo fmt` → `cargo clippy` → `cargo audit` → `cargo deny` → `cargo udeps` → `cargo build` → `cargo test`.
Lint config: `Cargo.toml` (`[workspace.lints]`) and `deny.toml`.

## Architecture

IskIn replaces the standard agent chat loop with a **session-based architecture** — many
specialised reasoning sessions running inside a single process, orchestrated through
a shared registry. All sessions share memory — a single source of truth.

### Session = Data + run_one_step()

A session is not a persistent actor. It is data in the registry — loaded from disk,
stepped by the orchestrator via `run_one_step()`, and persisted after every action.
Between steps, nothing runs. No parked threads, no parked channels.

What distinguishes a session is its **`SessionKind`** — the kind defines:
- **Tools** available (filesystem, messaging, delegation)
- **System prompt** loaded from the prompts directory
- **Constraints** (e.g. some sessions never touch the filesystem)

### Session Kinds

| Kind | Role | Stage |
|------|------|:---:|
| **Conversation** | Dialogue with the user. Classifies intent, asks clarifying questions, delegates. | — |
| **Main** | Plans, orchestrates, manages work sessions. Never executes work directly. | — |
| **Implementation** | Worker. Executes one plan item: reads code, makes changes, runs tests. | 4, 5 |
| **PlanningDialogue** | Free-form conversation to form a baseline `plan.md`. | 0 |
| **PlanningStrategy** | Generates one strategy — Minimal Fix, Balanced, or Deep Fix. | 1 |
| **PlanningMerge** | Deduplicates or ranks strategy outputs. | 1, 5 |
| **PlanningReview** | Adversarial review: checks coherence, catches LLM nonsense. | 1, 2, 5 |
| **PlanningFix** | Fixes a plan based on review feedback. | 1, 2 |
| **Verification** | Verifies a plan item against actual code on disk. | 3 |

Session lifecycle:
- **Active** — `run_one_step()` is executing (LLM call or tool execution)
- **Passive** — idle data in the registry; wakes only when another session sends it a message
- **Transcript** — append-only history of thoughts, tool calls, and tool results. Flushed to disk immediately after every push. Compaction drops old messages and replaces them with an LLM-generated summary

### Multi-Stage Planning

IskIn doesn't plan in one LLM call. Planning is a 5-stage pipeline:

| Stage | What happens |
|-------|-------------|
| **0 — Dialogue** | User and LLM form a free-form `plan.md` through conversation |
| **1 — Strategy** | 3 parallel streams generate strategies (Minimal / Balanced / Deep). Review, rank, user picks. |
| **2 — Refinement** | Selected strategy expanded into atomic items with 3-char IDs. 5-round review loop. |
| **3 — Verification** | Each item verified against actual code on disk. User-LLM dialogue to fix issues. |
| **4 — Execution** | Items executed sequentially via impl sessions. User can interact between items. |
| **5 — Cleanup** | Parallel reviewer sessions scan code for LLM artifacts (unused vars, dead code, plan comments). |

User decides at every stage: accept, modify, or reject.

### Key Design Decisions

- **LLM is a component, not the architecture.** The system is designed; the LLM executes within it.
- **Push, don't pull.** The system provides context (pinned data); the LLM doesn't search for it.
- **Verify, don't trust.** Every tool call passes 5-stage validation. Malformed LLM output is rejected with specific errors.
- **Transcripts are append-only.** No edits to history — preserves KV-cache across API calls.
- **Deterministic where possible.** Type system, validation, state machines — not "LLM will figure it out."

## Docs Map

| What | Where |
|---|---|
| **Vision & why** | [`docs/process/vision.md`](docs/process/vision.md) |
| **Architecture deep-dive** | [`docs/specs/architecture.md`](docs/specs/architecture.md) |
| **Decision log** | [`docs/process/decisions.md`](docs/process/decisions.md) |
| **Directory layout** | [`docs/concepts/directory-layout.md`](docs/concepts/directory-layout.md) |
| **Concepts** (streams, sessions) | [`docs/concepts/`](docs/concepts/) |
| **Specs** (tools, API, storage, planning, config) | [`docs/specs/`](docs/specs/) |
| **Process** (roadmap, milestones, audits) | [`docs/process/`](docs/process/) |
| **Web UI** | [`webui/README.md`](webui/README.md) |
| **AI coding rules** | [`AGENTS.md`](AGENTS.md) |
| **Docs hub** | [`docs/index.md`](docs/index.md) |

## Workspace

```
crates/           ← 10 Rust crates (cargo workspace)
  iskin/            binary entry — CLI, WebSocket server
  iskin_core/       assembler — state machine, stream orchestration, planning
  iskin_session/    session data model, transcript, compaction, registry
  iskin_prompts/    system prompts loaded from .md files
  iskin_llm/        DeepSeek API client — pure transport, no project knowledge
  iskin_env/        environment observation — read-only filesystem queries
  iskin_tools/      action execution — all mutations + 5-stage validation
  iskin_config/     configuration — CLI args, workspace paths
  iskin_logger/     structured logging
  iskin_types/      shared vocabulary — types, traits, zero IO, zero logic
webui/            ← TypeScript chat UI (separate project)
```

**Dependency direction** (strictly downward, no cycles):

```
iskin → iskin_core
          ├── iskin_env, iskin_tools     → iskin_config, iskin_types
          ├── iskin_llm, iskin_session   → iskin_types
          └── iskin_prompts              → iskin_types
iskin_config → iskin_types
```

**Boundary rules:**
- `iskin_env` observes, `iskin_tools` acts. No mutations in `iskin_env`, ever.
- `iskin_llm` is pure transport — it must not know about facts, goals, or why it is called.
- All knowledge of the whole system lives only in `iskin_core`.

## Milestones

| Milestone | Status | What |
|-----------|--------|------|
| **M1** | ✅ Complete | Single stream, typed transitions — validated core hypothesis |
| **M2** | ✅ Complete | Full three-stream architecture, WebSocket API, Web UI, planning |
| **M3** | ✅ Complete | Session data model, tool registry, transcript persistence, resumable sessions |
| **M4.1** | ✅ Complete | Foundation: config paths, session model, planner removal |
| **M4.2** | ✅ Complete | Stage 0 — initial dialogue, plan formation |
| **M4.3–4.7** | 📋 Planned | Stages 1–5 (strategy, refinement, verification, execution, cleanup) |
| **M5** | 📋 Planned | Web UI session management, GC policies |

See [`docs/process/roadmap.md`](docs/process/roadmap.md).
