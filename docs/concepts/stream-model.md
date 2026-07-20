# Stream Model — How IskIn Works

Status: ✅ IMPLEMENTED (M2.3–M2.9, complete 2026-07-17). `iskin_core` is now a stream orchestrator.
Supersedes: the old `iskin_core::run_once()` single-loop model (removed).

## Agent Identity

IskIn is a **single system, single process**. Three reasoning streams — conversation session, main session, implementation session —
run as async tasks inside one process. There are no agent boundaries.

**Shared memory is the foundation.** All streams share one [`WorldModel`] — a single
source of truth. This is NOT a bug or a shortcut — it is the architectural cornerstone.
Separate agents with separate memory would need to synchronise facts through messages,
introducing latency and inconsistency. Shared memory means every stream sees the same
facts immediately, with no sync protocol.

Streams communicate through tools — sending each other messages. The transport mechanism
(channels, files, whatever) is an implementation detail and irrelevant to the architecture.
What matters: they share memory, they exchange messages, they have different roles.

One conversation session. No parallel chats yet — not needed.

## Streams Are Reasoning Loops

Every stream runs the same fundamental loop — an LLM call, a tool call, a result, repeat.
Differences exist in tools and constraints, but the loop is identical across all three.
They are not separate agents — they are different **roles** within one system.

Each stream has exactly two states:

- **Active** — currently working. Waiting for a tool result or an LLM response.
- **Passive** — idle. Work is stopped until another stream sends it a message.

When a tool is called (or any significant event occurs), the transcript
must be flushed to disk immediately, not buffered in memory.

Full details: [`stream-lifecycle.md`](stream-lifecycle.md).

## Streams Think on Transcripts (decided 2026-07-18)

Every stream works on an **accumulated transcript** of its own messages:
thinking, tool calls, tool results, and system-injected fact messages.
Facts alone are not enough — without its action history the model loops,
re-trying things it just did. The model receives the transcript compacted
from the top (pinned context intact); the Web UI shows the full chat,
including injected fact messages. Details: [`fact-feed.md`](fact-feed.md).

## Three Session Types

### 1. conversation session

The dialogue with the user. The user says what they want. IskIn responds.

**Wakes on:** a user message, or a message from the main session.

**Sleeps when:**
- Waiting for a user response.
- Has reported everything needed — all work done.

- Only 1 conversation session (for now)
- Read/write: receives user messages, sends replies
- Delegates to the main session — never works itself

### 2. main session

The control stream. **Never executes actions.** Has no ability to read files, write files, or run commands.

**Sleeps only when:** all plans are completed, or all active plans are waiting for user input.
Can also invoke a **sleep tool** to wait while implementation sessions finish their work.

Responsibilities:
- Receives decomposed intent from the conversation session
- Creates plans
- Launches implementation sessions to execute plan pieces
- Receives reports from implementation sessions
- Decides: plan succeeded → report to user; plan failed → analyze why → report to user
- Manages parallel implementation sessions when tasks are independent

**Critical constraint:** the main session cannot touch the filesystem. It only manages. If an implementation session reports "clang not found", the main session must tell the user — it cannot install clang itself.

### 3. implementation session

A worker stream that executes a single piece of a plan. Separated from the main session so that
the main session can focus on the logic of solving the problem without diving into the details.

Typical duration: **1–20 minutes** of active work.

The implementation session receives a simple plan — what to do — and works autonomously.
If something is unclear or isn't working, it escalates to the main session for clarification.

- **System pre-fills context with the needed files and data** at creation time
- **This context is pinned at the TOP of the context window**
- **It CANNOT be forgotten or lost during context compression**
- The implementation session is given: goal, file paths, relevant project context
- It works, then reports back: "done" or "failed, here's why"

This is fundamentally different from a normal agent chat loop where compaction can push old messages out. The implementation session's initial context is immutable — the system guarantees it stays.

## Flow Examples

### Example 1: Create feature

```
User: "Create a config loader in iskin_config crate"

conversation session:
  → decomposes to: "Create config loader in crates/iskin_config/src/loader.rs
     with these requirements: read JSON, validate, return RawConfig"

main session:
  → creates plan: [1. write loader.rs, 2. add tests, 3. verify build]
  → launches implementation session with:
      context: [AGENTS.md, crates/iskin_config/Cargo.toml, iskin_types/src/config.rs]
      goal: "Implement config loader in crates/iskin_config/src/loader.rs"

implementation session:
  → works (read/write files, run cargo build, run tests)
  → reports: "done. loader.rs written, 3 tests pass, cargo build clean"

main session:
  → plan complete
  → tells conversation session: "Config loader implemented"

User sees: "Config loader implemented in iskin_config/src/loader.rs. 3 tests pass. Build clean."
```

### Example 2: Missing tool

```
User: "Run clang-format on the project"

conversation session:
  → decomposes to: "Run clang-format across crates/"

main session:
  → creates plan: [1. invoke clang-format on workspace]
  → launches implementation session

implementation session:
  → tries to run clang-format
  → fails: "clang-format: command not found"
  → reports to the main session: "FAILED. Environment does not have clang-format installed."

main session:
  → plan failed due to missing tool
  → MUST tell user — cannot install clang itself
  → tells conversation session: "clang-format is not installed in the environment"

User sees: "Cannot run clang-format: it's not installed. Please install it or provide an alternative."
```

### Example 3: Parallel implementation sessions

```
User: "Refactor iskin_ingress and iskin_selector to use new LayerSettings"

main session:
  → creates plan: [1. refactor ingress, 2. refactor selector]
  → launches TWO implementation sessions in parallel (tasks are independent):
      Impl A: context=[ingress/src/lib.rs, iskin_types/src/config.rs]; goal="use LayerSettings"
      Impl B: context=[selector/src/lib.rs, iskin_types/src/config.rs]; goal="use LayerSettings"

Impl A → reports "done"
Impl B → reports "done"

main session:
  → both complete
  → tells user: "Refactored iskin_ingress and iskin_selector to use LayerSettings"
```

## What the Pre-M2 Code Got Wrong (historical, fixed)

The old `iskin_core::run_once()` was a single loop:
```
input → ingress → store → select → llm → action → record
```

This is NOT the architecture. Nikita's design has:
- A main session that manages plans and delegates (never acts)
- implementation sessions that execute concrete tasks (with pinned context)
- A conversation session for user I/O

`iskin_core` needs to be redesigned as a stream orchestrator, not a single pipeline.
`iskin_tools` actions (ReadFile, WriteFile, RunCommand) are for implementation sessions, not for the main session.

## Open Questions

- How does the conversation session decompose user intent? (LLM call? structured? both?)
- How does the main session create a plan? (LLM generates plan, then spawns workers?)
- How does pinned initial context work technically? (separate system prompt section? separate messages with protected markers?)
- How does the main session decide parallel vs sequential?
- How does the main session handle partial implementation session failures in a multi-step plan?

## Milestone 3 — Tribunal (Monitor LLMs)

A separate correction layer. LLMs should not hit the same errors repeatedly.
The tribunal analyzes failures and injects corrective facts into memory.

```text
implementation session fails ("clang not found") 
  → Monitor LLM analyzes the failure log
  → Produces CorrectiveFact: "clang is not installed on this machine"
  → Fact stored in WorldModel with high weight + temporal decay
  → Next time main session sees "run clang" — checks corrective facts
  → "clang absent" → don't even try, tell user immediately
```

Key difference from normal memory: corrective facts are **proactive**.
Normal facts describe what happened. Corrective facts **block actions**
before they're attempted.

| # | What |
|---|---|
| M3.1 | Types: `MonitorVerdict`, `CorrectiveFact`, `FailureAnalysis`. `Monitor` trait |
| M3.2 | Impl monitor: on failure, analyzes log, extracts root cause → corrective fact |
| M3.3 | Corrective facts in WorldModel: high weight, temporal decay, proactive blocking |
| M3.4 | main session integration: check corrective facts before spawning Impl. If blocked → tell user why |
| M3.5 | Aggregation: N repeated same-class failures → escalate → max-weight corrective fact |

## Milestone 4 — Fact Cleanup (Garbage Collection)

Raw facts pile up. Duplicates, contradictions, low-confidence noise.
A separate pass that cleans the world model — deduplication, generalization, decay.

| # | What |
|---|---|
| M4.1 | Duplicate detection: same fact from different sources → merge, boost confidence |
| M4.2 | Generalization: "no gcc" + "no clang" + "no rustc" → "no compilers on this machine" |
| M4.3 | Contradiction resolution: fact A says X, fact B says not-X → lower both confidences, flag for review |
| M4.4 | Temporal decay GC: facts below confidence threshold + expired TTL → archive or delete |
| M4.5 | Fact compaction: merge related facts into summaries ("project structure at commit abc123") |

## See also

- [Interface](../specs/user-interface.md) — how users talk to IskIn (file-based M1, HTTP API M2+)
- [LLM & KV-cache](../specs/llm-and-cache.md) — why transcripts are append-only and how compaction must behave
