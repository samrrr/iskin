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

## D5 — Configuration strategy: hybrid (global paths + DI for LLM settings) (2026-07-16, decided)

**Decision:** Configuration is split into two categories with different access strategies:

1. **Infrastructure paths** (`workspace_root`, `memory_dir`, `prompts_dir`) — global `LazyLock<WorkspacePaths>` in `iskin_config` crate. Force-initialized in `main()` before creating any components. Accessed via `iskin_config::paths()`.

2. **Per-layer LLM settings** (`model`, `thinking`, `temperature` for ingress/selector/core/recorder/monitor) — `Arc<LayerSettings>`, passed through constructors (dependency injection). `AllLayerSettings` and `Limits` are loaded in `main()` and passed to `iskin_core::Core::new()`.

Config structures are defined in `iskin_types::config` (W1: used by >1 crate): `WorkspacePaths`, `LayerSettings`, `AllLayerSettings`, `Limits`, `RawConfig`, `ConfigError`.

**Rationale:**
- **Parallel streams (L5–L6):** architecture requires different reasoning streams to use different models (expensive for main reasoning, cheap for exploration, minimal for monitors). Global singleton gives one value per layer — not enough. DI allows `iskin_core` to create `DeepSeekCaller` with arbitrary `LayerSettings` per stream.
- **Paths are true infrastructure:** `workspace_root` does not vary between streams or layers. Passing it through 5+ constructors is boilerplate without engineering benefit. Global `LazyLock` with forced init in `main()` gives convenience without losing error control.
- **Testing:** per-layer LLM settings must be substitutable in tests (different temperature/model for prompt formatting checks). Global singleton would require env var + `#[serial]`, breaking test parallelism. DI solves this naturally.
- **CFM (P7):** explicit `Arc<LayerSettings>` in constructor signatures makes the dependency visible. `LazyLock<WorkspacePaths>` for paths is an acceptable compromise.
- **Fail-fast (P17):** config loading + validation happen in `main()` before creating components. On error — `process::exit(1)` with human-readable message and hint (`iskin init`).

**Consequence:**
- New crate `iskin_config` (depends only on `iskin_types`), containing global `LazyLock<WorkspacePaths>`.
- `iskin_memory`, `iskin_env`, `iskin_selector` depend on `iskin_config` for path access.
- `iskin_llm` does NOT depend on `iskin_config` — it receives `Arc<LayerSettings>` via constructor.
- `iskin_core::Core::new()` takes 2 params: `Arc<AllLayerSettings>` and `Arc<Limits>`. Internally ~25 lines distribute settings to components.
- If mutable settings are needed later: LLM part migrates to `Arc<RwLock<LayerSettings>>` or `tokio::watch`; infrastructure part stays unchanged.

**Mechanics:**
- Uses `std::sync::LazyLock` (Rust 1.80+, no external crates). No Mutex needed — settings are immutable after init.
- Loading: `serde_json` from JSON file. Validation (P16): temperature bounds [0.0, 2.0], non-empty model names, directory existence checks.

**Alternatives considered:**
- Full global singleton (Option A): rejected — blocks per-stream LLM variation, breaks test isolation, hides dependencies.
- Pure DI even for paths (Option B): rejected — paths are genuinely global, boilerplate without benefit.
- Env variables instead of config file: rejected — 20+ fields unreadable as env vars. JSON file is single source of truth.

**See also:** `docs/design/config-strategy.md` — full analysis (1105 lines, 12 criteria, code sketches).
