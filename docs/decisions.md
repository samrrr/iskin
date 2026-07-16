# IskIn — Decision Log

Append-only. Each entry: date, decision, rationale.

## D1 — Language: pure Rust (2026-07-16)

**Decision:** The entire project is implemented in Rust. No Python sidecars, no LangGraph, no hybrid runtime.

**Rationale:**
- Layer 4 (LLM as typed state transition function) maps directly onto Rust's type system: `enum Action`, `struct Transition`, serde. The compiler enforces "deterministic where possible".
- Layers 5–6 (parallel streams + monitors) map onto tokio tasks + channels.
- Project complexity lives in prompts and data models, not in the components; re-implementing reference-project ideas is cheaper than bridging two runtimes.
- A hybrid (Rust core + Python components over HTTP) loses the type-safety benefit at every boundary.

**Consequence:** reference projects (Engram, MemoryOS, NEXUS, Hindsight, SUBIT-64, Agento, Vektori, CTE) supply ideas and schemas only. Their code is not used.

## D2 — Project decomposition: cargo workspace, 10 crates (2026-07-16, decided)

**Decision:** cargo workspace with:

- `iskin_types` — shared vocabulary (types + traits), zero IO, zero logic
- `iskin_memory` — fact database: world model, storage, decay, contradictions, versioning, consolidation
- `iskin_selector` — memory read path: push-based context assembly per goal
- `iskin_recorder` — memory write path: classify and store what's worth remembering
- `iskin_ingress` — input → facts parsing
- `iskin_llm` — LLM caller, pure transport
- `iskin_env` — environment representative, observation only
- `iskin_tools` — action executor, all mutations + safety policy
- `iskin_core` — assembler: main loop, state machine, streams, monitors
- `iskin` (bin) — thin CLI entry

Dependency direction strictly downward: `iskin → iskin_core → {ingress, selector, recorder, env, tools, llm, memory} → iskin_types`.

**Boundary rules:**
- `iskin_env` observes, `iskin_tools` acts (Nikita: env is environment info, not tools — tools are a separate crate).
- `iskin_llm` knows nothing about facts; `iskin_memory` knows nothing about the LLM; all knowledge of the whole lives in `iskin_core`.
- Memory as a subsystem = `iskin_memory` (store) + `iskin_selector` (read) + `iskin_recorder` (write).

**Naming:** underscores everywhere (`iskin_types`, not `iskin-types`) — crate name, directory, and code identifier match exactly. Prefix mandatory (Nikita: bare `types`/`core` are too generic).

**Type placement:** a type/trait used by >1 crate lives in `iskin_types`; single-crate types stay private. No re-exports of `iskin_types` items from other crates — one canonical import path per type.

**Split rule:** a module graduates to its own crate only when it has a stable trait boundary and more than one consumer.

**Why `iskin_types` exists at all** (C++ has no such requirement): Rust has no headers/forward declarations — using a foreign type means depending on its entire crate; and the crate graph must be a DAG (cycles are compile errors). A bottom vocabulary crate is the Rust idiom for C++'s shared `common/` headers.

## D3 — Storage: JSON on disk (2026-07-16, decided)

**Decision:** the fact database persists as JSON (`serde_json`). No SQL, no embedded DB. Nikita's call.

**Implementation shape:** world model lives in RAM (indexed by `FactId`/`EntityId`); disk is a JSON snapshot, written atomically (temp file + rename). Queries run against the in-memory structures, not the file.

**Escape hatch:** storage is hidden behind the `FactStore` trait in `iskin_types` — if the fact base outgrows RAM or snapshot writes get slow, the backend can be swapped without touching consumers.

## D4 — Entity-graph relations (2026-07-16, decided)

**Decision:** the world model is an entity graph, not a flat tag space. Entities (files, users, projects, hosts, programs) are typed nodes with identity; `Relation` edges connect them (`belongs_to`, `depends_on`, `contains`, `runs_on`, `owned_by`, `same_as`). Facts reference entities, not loose tags.

**Why:**
- Tags ("file", "important", "urgent") are orphan strings — no identity, no structure, duplicates guaranteed.
- Entities are canonical nodes: every file in the system has exactly one `EntityId`. `iskin_env` re-observing the same file updates the existing entity.
- Relationships form the graph that makes push-based context selection actionable: "facts about this project" → traverse `belongs_to` edges from project → facts bound to every file.

**Rust representation:** `Relation` struct in `iskin_types::relation`; `EntityGraph` trait (`related(id, kind) → Vec<EntityId>`) in `iskin_types::traits`; implementation in `iskin_memory` with `petgraph`. Canonical relation kind constants in `relation::kind` module (free-form strings allowed for domain relations).

**Principles:** P24 (Tags vs. Entities) and P25 (Facts Bind to Entities) in AGENTS.md.
