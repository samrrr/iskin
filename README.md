# IskIn — New-Generation AI Agent

A custom AI agent with a cognitive architecture beyond the ReAct chat-loop paradigm.
Not "chat history + tools" — a cognitive system with factual memory, parallel reasoning streams,
and meta-cognitive control.

**Language: pure Rust.** No Python sidecars, no external orchestration frameworks.

## Quick Start

```bash
# Build
cargo build --workspace

# Test (units + integration, no LLM tokens)
cargo test --workspace

# Run (with a config)
cp config.user.example config.user
# edit config.user — add your DeepSeek API key
cargo run -- --workspace . --config config.user
```

## Architecture

IskIn replaces the standard agent chat loop with a **designed cognitive architecture** of 7 layers:

| Layer | Role | Docs |
|---|---|---|
| L1 — Ingress | Messages → structured facts | `docs/specs/architecture.md` |
| L2 — World Model | Entity graph with decay, confidence, versioning | `docs/specs/architecture.md` |
| L3 — Push Memory | System injects relevant facts — LLM doesn't search | `docs/specs/architecture.md` |
| L4 — LLM Interface | Typed state transitions, not chat | `docs/specs/architecture.md` |
| L5 — Parallel Streams | Multiple LLM calls in parallel on sub-tasks | `docs/concepts/stream-model.md` |
| L6 — Monitors | LLMs watch streams, decide: merge/continue/kill | `docs/specs/architecture.md` |
| L7 — Recorder | Classifies and stores what's worth remembering | `docs/specs/architecture.md` |

## Docs Map

| What | Where |
|---|---|
| **Vision & why** | [`docs/process/vision.md`](docs/process/vision.md) |
| **Architecture deep-dive** | [`docs/specs/architecture.md`](docs/specs/architecture.md) |
| **Decision log** | [`docs/process/decisions.md`](docs/process/decisions.md) |
| **Directory layout** | [`docs/concepts/directory-layout.md`](docs/concepts/directory-layout.md) |
| **Concepts** (streams, sessions, plans) | [`docs/concepts/`](docs/concepts/) |
| **Specs** (tools, API, storage, config) | [`docs/specs/`](docs/specs/) |
| **Process** (roadmap, milestones, audits) | [`docs/process/`](docs/process/) |
| **AI coding rules** | [`AGENTS.md`](AGENTS.md) |
| **Docs hub** | [`docs/index.md`](docs/index.md) |

## Workspace

```
crates/           ← 10 Rust crates (cargo workspace)
  iskin/            binary entry
  iskin_core/       orchestrator, state machine, streams
  iskin_ingress/    input → facts
  iskin_memory/     world model, storage
  iskin_selector/   push-based context assembly
  iskin_recorder/   memory write path
  iskin_llm/        DeepSeek client, pure transport
  iskin_env/        environment observation (read-only)
  iskin_tools/      action execution (mutations)
  iskin_types/      shared vocabulary, traits
  iskin_config/     infrastructure paths
  iskin_session/    session data model
  iskin_prompts/    prompt templates
  iskin_logger/     structured logging
webui/            ← TypeScript chat UI
```
