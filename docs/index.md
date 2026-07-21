# IskIn Documentation

## Concepts

Foundational ideas and models. Read these before specs.

| File | What |
|---|---|
| [`stream-model.md`](concepts/stream-model.md) | Conversation / Main / Impl streams, flow examples |
| [`stream-lifecycle.md`](concepts/stream-lifecycle.md) | Active/Passive states, what a single stream is |
| [`session-structure.md`](concepts/session-structure.md) | Session data model, in-memory and on-disk representation |
| [`plan-model.md`](concepts/plan-model.md) | Plan graph model (DAG), not flat step list |
| [`fact-feed.md`](concepts/fact-feed.md) | Incremental fact injection into reasoning streams |
| [`directory-layout.md`](concepts/directory-layout.md) | Config / data / project directory conventions |

## Specifications

Technical contracts and formats.

| File | What |
|---|---|
| [`architecture.md`](specs/architecture.md) | 7-layer cognitive architecture, crate map, component table |
| [`tools.md`](specs/tools.md) | Tool definition, registry, 5-stage validation, error feedback |
| [`deepseek-api.md`](specs/deepseek-api.md) | DeepSeek V4 Flash API: message format, thinking mode, tool calling |
| [`api-contract.md`](specs/api-contract.md) | WebSocket API contract (server ↔ Web UI) |
| [`planning-architecture.md`](specs/planning-architecture.md) | Multi-stage iterative planning — overview, pipeline, validation rules |
| [`planning-stage0.md`](specs/planning-stage0.md) | Stage 0 — initial dialogue, free-form plan formation |
| [`planning-stage1.md`](specs/planning-stage1.md) | Stage 1 — strategy generation (3 streams, review, ranking) |
| [`planning-stage2.md`](specs/planning-stage2.md) | Stage 2 — code-level refinement (atomic items, per-item files) |
| [`planning-stage3.md`](specs/planning-stage3.md) | Stage 3 — final verification against actual code |
| [`planning-stage4.md`](specs/planning-stage4.md) | Stage 4 — plan execution (manager + impl sessions per item) |
| [`planning-stage6.md`](specs/planning-stage6.md) | Stage 6 — cleanup (review code for LLM artifacts, fix) |
| [`user-interface.md`](specs/user-interface.md) | Communication interface — file-based (M1) and HTTP/WS (M2+) |
| [`llm-and-cache.md`](specs/llm-and-cache.md) | LLM physics, KV-cache, why transcripts are append-only |
| [`storage.md`](specs/storage.md) | Three separate stores, never mixed |
| [`decomposer.md`](specs/decomposer.md) | Two-stage intent understanding (assess → decide) |
| [`config-strategy.md`](specs/config-strategy.md) | Configuration strategy analysis (Russian) |

## Process

Roadmap, milestones, decisions, and engineering plans.

| File | What |
|---|---|
| [`vision.md`](process/vision.md) | Why IskIn exists — manifesto against the chat-loop paradigm |
| [`decisions.md`](process/decisions.md) | Append-only decision log (D1–D5) |
| [`roadmap.md`](process/roadmap.md) | Milestones — M2 (complete), M3+ (planned) |
| [`m3.md`](process/m3.md) | Milestone 3: session model implementation |
| [`session-engineering.md`](process/session-engineering.md) | Code changes needed for session model |
| [`audit-agent-loops.md`](process/audit-agent-loops.md) | Audit of agent-loop patterns against stream model |
