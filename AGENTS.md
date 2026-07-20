# AGENTS.md — IskIn Project

## Project

Building a custom AI agent with a cognitive architecture beyond the ReAct chat-loop paradigm.
Not "chat history + tools" — a cognitive system with factual memory, parallel reasoning streams, and meta-cognitive control.

## 🧱 Fundamental Design Principles

**⛔ P1-P25 are immutable by LLMs.** Only Nikita modifies these. Neither the parent agent nor sub-agents may add, remove, or renumber principles in this series.

### P1 — KISS (Keep It Simple, Stupid)
Every component starts as the simplest thing that works. Before making it smarter: show me the bug, the benchmark, or the crash. No evidence → no change. You aren't gonna need it later.

### P2 — DRY (Don't Repeat Yourself)
No copy-pasted code doing the same thing lands in master. Before commit: find identical blocks, extract one, call it.

### P3 — YAGNI (You Aren't Gonna Need It)
Don't add features nobody asked for. A feature without a specific request is a bug waiting to happen. Build what's needed, not what you imagine might be needed.

### P4 — SOLID
Follow SOLID principles. When a class or module violates any of the five — stop and refactor before committing.

### P5 — SoC (Separation of Concerns)
If multiple concepts are mixed in one place, separate them. Hard limit: function over 100 lines, class over 1000 lines — stop and split.

### P6 — Encapsulate What Changes
When you're about to write the second implementation of something — extract an interface. Until then, concrete is fine.

## ✍️ Clean and Readable Code

### P7 — CFM (Code for the Maintainer)
Code is read by LLMs, humans rarely touch it. Write for machine comprehension: explicit types, clear module boundaries, no clever tricks that confuse an LLM with 8K context. If an LLM can't understand it in one pass, it's too complex. LLMs cannot debug — every error must be logged explicitly with enough context to diagnose without running the code.

### P8 — POLA (Principle of Least Astonishment)
An LLM builds a mental model from function names and type signatures. If `fn save(path)` deletes the file first, the LLM will never see it coming. Behavior must match the most obvious interpretation of the name.

### P9 — Meaningful Names
Variable names must denote exactly what they contain. Always use full names, never abbreviations or single letters. `response_body_bytes` — good. `r` — rejected.

### P10 — Self-Documenting Code
Comments are a last resort. Before writing a comment, ask: can I rename something, extract a function, or add a type alias to make this obvious without words?

### P11 — Comments for the LLM, Not for History
Comments are for the LLM reading the code next time. Document how any complex algorithm works and why it was chosen. TODO comments are fine — they reference a known issue. No author names, dates, changelogs, or removed code — git has all of that.

### P12 — Functions Do One Thing
An LLM can reason about a 20-line function in one pass. A 200-line function forces it to hold state across multiple reads. If a function doesn't fit in one screen — split. Each function does one thing, named as one verb+noun.

### P13 — No Magic Numbers/Strings
No bare literals in logic. Config values go in config files. Magic numbers go in named constants. Strings used for routing/keys/commands go in string constants. Exceptions: 0, 1, -1 in arithmetic.

### P14 — Consistent Code Style
Never argue about formatting. `cargo fmt` and `cargo clippy` are the final word. If Clippy warns, fix it — no exceptions, no `#[allow]` without a comment explaining why.

### P15 — Work at One Level of Abstraction
High level: "process the request." Low level: "allocate a 4K buffer." Don't mix them in one function. If a function reads like a debug trace — it's too low. If it reads like a readme outline — it's too high.

## 🛡️ Reliability and Security

### P16 — Never Trust Input Data
Parse at the edge, validate once. Every byte entering the system — LLM output, HTTP bodies, file contents, env vars — is parsed into a strict type before any logic touches it. No raw strings or untyped data past the boundary module. Inside the system, everything is typed. Validation failures are errors, not defaults.

### P17 — FF (Fail Fast)
If something is wrong, stop immediately. No silent fallbacks, no swallowed errors, no `.unwrap_or_default()` without a comment. Panic with context or return `Err` — never continue with bad state. Every error must be logged immediately with full context.

### P18 — Handle Errors Properly
Every `Result` must be handled. Propagation with `?` is handling. `.unwrap()` is not — it turns a recoverable error into a crash without context. `.expect()` is only acceptable when the invariant is provably impossible to violate, with a comment explaining the proof.

## 🛠️ Development Process

### P19 — Avoid Premature Optimization
Readability beats performance until profiling proves otherwise. No optimization without a benchmark. No micro-optimizations in PRs that aren't fixing a measured regression. Correct first, profile second, optimize last.

### P20 — Write Automated Tests
LLMs change code aggressively. Tests are the only safety net. Every public function has a test. Every bug fix adds a regression test first. If an LLM can break it, a test must catch it.

### P21 — BSR (Boy Scout Rule)
LLMs generate mess quickly — extra variables, dead paths, over-nested logic. Before committing any change: look at the touched file. Is there something worse than when you found it? Fix it. The LLM has the context right now — use it.

### P22 — Modularity
An LLM can hold one module in its context window. If explaining one module requires referencing three others, the boundaries are wrong. Each module has one clear responsibility, one public API, and no circular dependencies.

### P23 — Dead Code Doesn't Work — Delete It
LLMs read dead code as if it's live and build incorrect mental models from it. Dead code is worse than no code — it's misleading code. If it's not called, not tested, not in a code path — delete it. Git remembers, the LLM shouldn't have to.

### P24 — No Backward Compatibility
This is a greenfield project. There is no deployed user base, no production data to migrate, no old clients to support. Never keep legacy code paths, compatibility shims, `// TODO: remove after migration` blocks, or dual-write schemes for old formats. When the format changes, the old one is deleted — not deprecated, not kept "just in case". Delete first, then build the new thing. Git history is the only archive.

## 📦 Workspace Rules (cargo)

The project is a cargo workspace of 10 crates. Full map: `docs/specs/architecture.md`, decision log: `docs/process/decisions.md`.

### W1 — Type Placement
A type or trait used by more than one crate lives in `iskin_types`. A type used by one crate stays private to that crate. When a private type gains a second consumer — move it to `iskin_types`, don't duplicate it.

### W2 — No Re-exports
Never `pub use` items from `iskin_types` (or any other crate) in another crate's public API. Every shared type has exactly one canonical import path: `iskin_types::fact::Fact`, never `iskin_memory::Fact`.

### W3 — Dependency Direction
Strictly downward, no cycles: `iskin → iskin_core → {ingress, selector, recorder, env, tools, llm, memory} → iskin_types`. If a change seems to require an upward or sideways dependency, the design is wrong — stop and rethink; usually the shared piece belongs in `iskin_types`.

### W4 — Crate Boundaries
- `iskin_env` observes, `iskin_tools` acts. No mutations in `iskin_env`, ever.
- `iskin_llm` is pure transport: it must not know about facts, goals, or why it is called.
- `iskin_memory` is passive storage: it must not know about the LLM.
- All knowledge of the whole system lives only in `iskin_core`.

### W5 — Naming
Crate names use underscores everywhere (`iskin_types`): `Cargo.toml` name, directory name, and code identifier match exactly. No dashes.

## 🧠 Knowledge Representation

### P24 — Tags vs. Entities (Knowledge Principle)
Tags are flat orphan strings: anything on anything, no identity, no structure. Entities are nodes in a graph with identity, properties, and relationships. Never use tags where an entity reference belongs. If something is a concrete object in the world model (file, user, project, host, program) — it is an entity, not a tag. Relations between entities (`belongs_to`, `depends_on`, `contains`) form the structure that makes push-based context selection possible. A tag system collapses into grep; an entity graph enables traversal-based reasoning.

### P25 — Facts Bind to Entities, Not to Text
Every fact in the world model carries an `entities` field referencing the entity graph. A fact without entity bindings is invisible to the selector — it cannot be surfaced in context because the system cannot determine when it is relevant. Text search is not a substitute: "Cargo.toml" as a substring match on a statement reconnects manually what the entity graph maintains structurally.

## 📋 Project-Specific Rules

Rules in this section are IskIn-specific — not universal programming principles. They may be added or revised as the project evolves, but only by Nikita or with Nikita's explicit approval.

### TR1 — Three Test Types

Tests are divided into three types.

| Type | Name | What it checks | Rot resistance | Run by |
|---|---|---|---|---|
| 1 | Unit | Individual function logic | ✅ Immune — tests code, not LLM | Everyone |
| 2 | Integration (reach LLM) | Binary starts, loads config, assembles context, reaches LlmCaller with non-empty prompt | ✅ Immune — checks pipeline liveness, not LLM output quality | Everyone |
| 3 | Integration (LLM) | Full pipeline, real LLM response, filesystem result afterward | ⚠️ Prompt changes → expected behaviour shifts | **ONLY Nikita** |

**Type 2 mechanism:** binary `iskin` accepts `--dry-run`. In this mode, the pipeline runs normally up to the LLM call boundary — then instead of calling DeepSeek, it validates that the assembled prompt is non-empty and reports success. No tokens consumed, no scripted responses to maintain.

```rust
// crates/iskin/tests/reaches_llm.rs
#[test]
fn hello_world_reaches_llm() {
    let sandbox = TempDir::new().unwrap();
    // set up project/config/memory dirs
    let output = Command::new(env!("CARGO_BIN_EXE_iskin"))
        .arg("--workspace").arg(&project)
        .arg("--config").arg(&config)
        .arg("--memory").arg(&memory)
        .arg("--goal").arg("Create Rust hello world")
        .arg("--dry-run")
        .output().unwrap();
    assert!(output.status.success());
}
```

**Type 3 mechanism:** tests compile always, use `#[ignore]`, call real LLM:

```rust
#[test]
#[ignore = "LLM tokens — run: cargo test --test hello_world_real -- --ignored"]
fn hello_world_creates_project() {
    // Same setup, no --dry-run → real LLM, real filesystem result
    assert!(project.join("src/main.rs").exists());
}
```

**Command mapping:**
- Sub-agents and CI: `cargo test --workspace` (types 1 + 2)
- Nikita manually: `cargo test --workspace -- --ignored` (types 1 + 2 + 3)

### TR2 — No Silent Exits, Even in Hopeless Paths

When code reaches a state where recovery is genuinely impossible — poisoned mutex, detached thread with no way to propagate an error, failure inside a cleanup path — "nothing we can do" never justifies a silent return or silent exit. Log the error first, with enough context to diagnose (what was locked, what thread, what operation was in flight), then bail out.

```rust
// WRONG: exit silently instead of panicking in a detached thread
let Ok(guard) = shared_state.lock() else { return };

// RIGHT: leave a trace, then bail out
let Ok(guard) = shared_state.lock() else {
    log::error!("timeout-kill thread: mutex poisoned, cannot inspect child process state; exiting watcher");
    return;
};
```

Rationale: LLMs cannot debug interactively (P7) — the log is the only evidence a failure path was ever taken. A silent exit hides the failure from the log, from the LLM reading it, and from the tribunal (M3). This extends P17: fail fast says stop immediately; TR2 says even a hopeless stop must leave a trace. Silence is the only forbidden option.
