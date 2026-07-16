# AGENTS.md — IskIn Project

## Project

Building a custom AI agent with a cognitive architecture beyond the ReAct chat-loop paradigm.
Not "chat history + tools" — a cognitive system with factual memory, parallel reasoning streams, and meta-cognitive control.

## 🧱 Fundamental Design Principles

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
