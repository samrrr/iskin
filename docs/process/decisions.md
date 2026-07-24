# IskIn — Decision Log

Append-only. Each entry: date, decision, rationale.

## D1 — Language: pure Rust (2026-07-16)

**Decision:** The entire project is implemented in Rust. No Python sidecars, no LangGraph, no hybrid runtime.

**Rationale:**
- The LLM-as-state-transition model maps directly onto Rust's type system: `enum Action`, `struct Transition`, serde. The compiler enforces "deterministic where possible".
- Layers 5–6 (parallel streams + monitors) map onto tokio tasks + channels.
- Project complexity lives in prompts and data models, not in the components; re-implementing reference-project ideas is cheaper than bridging two runtimes.
- A hybrid (Rust core + Python components over HTTP) loses the type-safety benefit at every boundary.

**Consequence:** reference projects (Engram, MemoryOS, NEXUS, Hindsight, SUBIT-64, Agento, Vektori, CTE) supply ideas and schemas only. Their code is not used.

## D2 — Project decomposition: cargo workspace, 10 crates (2026-07-16, decided)

**Decision:** cargo workspace with:

- `iskin_types` — shared vocabulary (types + traits), zero IO, zero logic
- `iskin_session` — session data model, transcript, registry
- `iskin_llm` — LLM caller, pure transport
- `iskin_env` — environment representative, observation only
- `iskin_tools` — action executor, all mutations + safety policy
- `iskin_prompts` — system prompts loaded from .md files
- `iskin_config` — configuration, CLI args, workspace resolution
- `iskin_logger` — structured logging
- `iskin_core` — assembler: main loop, state machine, streams
- `iskin` (bin) — thin CLI entry

Dependency direction strictly downward: `iskin → iskin_core → {env, tools, llm, session} → iskin_types`.

**Boundary rules:**
- `iskin_env` observes, `iskin_tools` acts (Nikita: env is environment info, not tools — tools are a separate crate).
- `iskin_llm` knows nothing about the project structure; all knowledge of the whole lives in `iskin_core`.

**Naming:** underscores everywhere (`iskin_types`, not `iskin-types`) — crate name, directory, and code identifier match exactly. Prefix mandatory (Nikita: bare `types`/`core` are too generic).

**Type placement:** a type/trait used by >1 crate lives in `iskin_types`; single-crate types stay private. No re-exports of `iskin_types` items from other crates — one canonical import path per type.

**Split rule:** a module graduates to its own crate only when it has a stable trait boundary and more than one consumer.

**Why `iskin_types` exists at all** (C++ has no such requirement): Rust has no headers/forward declarations — using a foreign type means depending on its entire crate; and the crate graph must be a DAG (cycles are compile errors). A bottom vocabulary crate is the Rust idiom for C++'s shared `common/` headers.

The current crate map is maintained in [`architecture.md`](../specs/runtime/architecture.md). This entry records the original decision.

## D3 — Storage: JSON on disk (2026-07-16) — REMOVED 2026-07-21

Superseded. Fact-based storage approach removed from architecture.

## D4 — Entity-graph relations (2026-07-16) — REMOVED 2026-07-21

Superseded. Entity graph tied to fact model, removed with it.

## D5 — Configuration: folders-config.json binds the three root directories (2026-07-16, updated 2026-07-24)

**Decision:** The three root directories are declared in `bin/folders-config.json`:

```json
{
  "storage_path": "../storage",
  "workspace_path": "../workspace"
}
```

Paths are resolved relative to `bin/`. This is the single configuration file
for directory binding — no other config files control paths.

Per-layer LLM settings (`model`, `thinking`, `temperature`) are passed through
constructors as `Arc<LayerSettings>` (dependency injection). These are loaded
from `storage/config/api.json` (merged with optional `config.json.user`).

**Rationale:**
- **Parallel streams:** architecture requires different reasoning streams to use different models. DI allows `iskin_core` to create callers with arbitrary `LayerSettings` per stream.
- **Paths are genuine infrastructure:** `storage_path` and `workspace_path` do not vary between streams. A single JSON file in `bin/` is sufficient.
- **Testing:** per-layer LLM settings must be substitutable in tests. DI solves this naturally.
- **Fail-fast (P17):** config loading + validation happen before creating components. On error — `process::exit(1)` with human-readable message.

**Consequence:**
- `bin/folders-config.json` is the only mutable file in `bin/`.
- `iskin_llm` does NOT depend on path config — it receives `Arc<LayerSettings>` via constructor.
- `iskin_core::Core::new()` takes `Arc<AllLayerSettings>` and `Arc<Limits>`.

**Mechanics:**
- `serde_json` from JSON file. Validation: directory existence checks for `storage_path` and `workspace_path` at startup.

**See also:** `docs/specs/runtime/storage.md` — full directory layout.
