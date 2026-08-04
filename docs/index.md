# IskIn Documentation

## Concepts

Foundational ideas and models. Read these before specs.

| File | What |
|---|---|
| [`stream-model.md`](concepts/stream-model.md) | Session types owned by stages, ENV model (planned), transcripts |
| [`stream-lifecycle.md`](concepts/stream-lifecycle.md) | Active/Passive states, wake/sleep, tool sets |
| [`session-structure.md`](concepts/session-structure.md) | Session data model, transcript, compaction, registry |

## Specifications

### Runtime

Core infrastructure, config, storage, testing.

| File | What |
|---|---|
| [`architecture.md`](specs/runtime/architecture.md) | Architecture, crate map, component table |
| [`config-strategy.md`](specs/runtime/config-strategy.md) | Configuration: static constants, folders-config.json, api.json |
| [`storage.md`](specs/runtime/storage.md) | Directory layout, plan structure, session storage |
| [`testing.md`](specs/runtime/testing.md) | Testing strategy — unit (only_ram) vs integration (--config) |

### LLM

Model provider, caching, intent understanding.

| File | What |
|---|---|
| [`deepseek-api.md`](specs/llm/deepseek-api.md) | DeepSeek API: message format, thinking mode, tool calling |
| [`llm-and-cache.md`](specs/llm/llm-and-cache.md) | LLM physics, KV-cache, why transcripts are append-only |

### API

WebSocket protocol, user interface.

| File | What |
|---|---|
| [`api-contract.md`](specs/api/api-contract.md) | WebSocket API contract — endpoint, protocol, channels, test flow |
| [`messages.md`](specs/api/messages.md) | Message catalog — every `{type}` sent between server and UI |
| [`user-interface.md`](specs/api/user-interface.md) | Communication interface — M1 (file) and M2+ (WebSocket) |

### Tools

| File | What |
|---|---|
| [`tools.md`](specs/tools/tools.md) | Tool definition, registry, 5-stage validation, error feedback |

### State

Multi-stage planning pipeline.

| File | What |
|---|---|
| [`architecture.md`](specs/state/architecture.md) | Overview, pipeline, validation rules |
| [`stage-0.md`](specs/state/stage-0.md) | Stage 0 — initial dialogue, free-form plan formation |
| [`stage-1.md`](specs/state/stage-1.md) | Stage 1 — strategy generation (3 streams, review, ranking) |
| [`stage-2.md`](specs/state/stage-2.md) | Stage 2 — code-level refinement (atomic items, per-item files) |
| [`stage-3.md`](specs/state/stage-3.md) | Stage 3 — final verification against actual code |
| [`stage-4.md`](specs/state/stage-4.md) | Stage 4 — plan execution (orchestrator + impl sessions per item) |
| [`stage-5.md`](specs/state/stage-5.md) | Stage 5 — cleanup (review code for LLM artifacts, fix) |

### Web UI

| File | What |
|---|---|
| [`ui.md`](specs/webui/ui.md) | WebUI design: two tabs (stage view + sessions list) |

## Process

Roadmap, milestones, decisions, and engineering plans.

| File | What |
|---|---|
| [`vision.md`](process/vision.md) | Why IskIn exists — manifesto against the chat-loop paradigm |
| [`decisions.md`](process/decisions.md) | Append-only decision log (D1, D2, D5) |
| [`m1.md`](process/m1.md) | M1 — Proof of Concept (READONLY) |
| [`m2.md`](process/m2.md) | M2 — Full Architecture (READONLY) |
| [`m3.md`](process/m3.md) | M3 — Session Model (READONLY) |
| [`m4.md`](process/m4.md) | M4 — State Architect Refactoring (PLANNED) |
| [`m5.md`](process/m5.md) | M5 — Web UI & Polish (PLANNED) |
| [`m5.md`](process/m5.md) | M5 — Web UI & Polish (PLANNED) |
| [`m5.md`](process/m5.md) | M5 — Web UI & Polish (PLANNED) |
