# IskIn — Decision Log

Append-only. Each entry: date, decision, rationale.

## D1 — Language: pure Rust (2026-07-16)

**Decision:** The entire project is implemented in Rust. No Python
sidecars, no LangGraph, no hybrid runtime.

**Rationale:**
- The LLM-as-state-transition model maps directly onto Rust's type
  system: `enum Action`, `struct Transition`, serde. The compiler
  enforces "deterministic where possible".
- Parallel sessions map onto tokio tasks + channels.
- A hybrid (Rust core + Python components over HTTP) loses the
  type-safety benefit at every boundary.

## D2 — Project decomposition: cargo workspace (2026-07-16)

**Decision:** cargo workspace. Current crate map is maintained in
[`architecture.md`](../specs/runtime/architecture.md). This entry
records the original decision.

**Rules:**
- Dependency direction strictly downward: `iskin → iskin_core → {...} → iskin_types`.
- A type/trait used by >1 crate lives in `iskin_types`.
- Underscores everywhere (`iskin_types`, not `iskin-types`).

## D3 — Storage: JSON on disk (2026-07-16) — REMOVED 2026-07-21

Superseded. Fact-based storage approach removed from architecture.

## D4 — Entity-graph relations (2026-07-16) — REMOVED 2026-07-21

Superseded. Entity graph tied to fact model, removed with it.

## D5 — Configuration: folders-config.json (2026-07-16, updated 2026-07-24)

**Decision:** Directory layout declared in `bin/folders-config.json`
(`storage_path`, `workspace_path`). API credentials in
`storage/config/api.json` with optional `config.json.user` override.
LLM settings passed through constructors (DI).

Full details: [`config-strategy.md`](../specs/runtime/config-strategy.md),
directory layout: [`storage.md`](../specs/runtime/storage.md).

**Rationale:**
- Parallel sessions need different LLM settings → DI.
- Paths are infrastructure → single JSON file in `bin/`.
- Testing: `only_ram` flag for unit tests, `--config` override for integration.
