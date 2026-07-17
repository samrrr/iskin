# Stream Model — How IskIn Works

Status: captured from Nikita, 2026-07-16. NOT implemented.
Supersedes: the current `iskin_core::run_once()` single-loop model.

## Agent Identity

IskIn is **1 agent**. Single agent, single user conversation.
One conversation stream. No parallel chats yet — not needed.

## Three Stream Types

### 1. User Conversation Stream

The dialogue with the user. The user says what they want. IskIn responds.

- Only 1 conversation stream (for now)
- Read/write: receives user messages, sends replies
- Delegates to the main thinking stream — never works itself

### 2. Main Thinking Stream (Orchestrator)

The brain. **Never executes actions.** Has no ability to read files, write files, or run commands.

Responsibilities:
- Receives decomposed intent from the conversation stream
- Creates plans
- Launches Impl streams to execute plan pieces
- Receives reports from Impl streams
- Decides: plan succeeded → report to user; plan failed → analyze why → report to user
- Manages parallel Impl streams when tasks are independent

**Critical constraint:** the main stream cannot touch the filesystem. It only manages. If an Impl stream reports "clang not found", the main stream must tell the user — it cannot install clang itself.

### 3. Impl Stream (Implementation Worker)

A worker that executes a single piece of a plan. Like a chat agent, but with a critical difference:

- **System pre-fills context with the needed files and data** at creation time
- **This context is pinned at the TOP of the context window**
- **It CANNOT be forgotten or lost during context compression**
- The Impl stream is given: goal, file paths, relevant project context
- It works, then reports back: "done" or "failed, here's why"

This is fundamentally different from a normal agent chat loop where compaction can push old messages out. The Impl stream's initial context is immutable — the system guarantees it stays.

## Flow Examples

### Example 1: Create feature

```
User: "Create a config loader in iskin_config crate"

Conversation Stream:
  → decomposes to: "Create config loader in crates/iskin_config/src/loader.rs
     with these requirements: read JSON, validate, return RawConfig"

Main Stream:
  → creates plan: [1. write loader.rs, 2. add tests, 3. verify build]
  → launches Impl stream with:
      context: [AGENTS.md, crates/iskin_config/Cargo.toml, iskin_types/src/config.rs]
      goal: "Implement config loader in crates/iskin_config/src/loader.rs"

Impl Stream:
  → works (read/write files, run cargo build, run tests)
  → reports: "done. loader.rs written, 3 tests pass, cargo build clean"

Main Stream:
  → plan complete
  → tells Conversation Stream: "Config loader implemented"

User sees: "Config loader implemented in iskin_config/src/loader.rs. 3 tests pass. Build clean."
```

### Example 2: Missing tool

```
User: "Run clang-format on the project"

Conversation Stream:
  → decomposes to: "Run clang-format across crates/"

Main Stream:
  → creates plan: [1. invoke clang-format on workspace]
  → launches Impl stream

Impl Stream:
  → tries to run clang-format
  → fails: "clang-format: command not found"
  → reports to Main: "FAILED. Environment does not have clang-format installed."

Main Stream:
  → plan failed due to missing tool
  → MUST tell user — cannot install clang itself
  → tells Conversation Stream: "clang-format is not installed in the environment"

User sees: "Cannot run clang-format: it's not installed. Please install it or provide an alternative."
```

### Example 3: Parallel Impl streams

```
User: "Refactor iskin_ingress and iskin_selector to use new LayerSettings"

Main Stream:
  → creates plan: [1. refactor ingress, 2. refactor selector]
  → launches TWO Impl streams in parallel (tasks are independent):
      Impl A: context=[ingress/src/lib.rs, iskin_types/src/config.rs]; goal="use LayerSettings"
      Impl B: context=[selector/src/lib.rs, iskin_types/src/config.rs]; goal="use LayerSettings"

Impl A → reports "done"
Impl B → reports "done"

Main Stream:
  → both complete
  → tells user: "Refactored iskin_ingress and iskin_selector to use LayerSettings"
```

## What Current Code Gets Wrong

The current `iskin_core::run_once()` is a single loop:
```
input → ingress → store → select → llm → action → record
```

This is NOT the architecture. Nikita's design has:
- A main stream that manages plans and delegates (never acts)
- Impl streams that execute concrete tasks (with pinned context)
- A conversation stream for user I/O

`iskin_core` needs to be redesigned as a stream orchestrator, not a single pipeline.
`iskin_tools` actions (ReadFile, WriteFile, RunCommand) are for Impl streams, not for the main stream.

## Open Questions

- How does the conversation stream decompose user intent? (LLM call? structured? both?)
- How does the main stream create a plan? (LLM generates plan, then spawns workers?)
- How does pinned initial context work technically? (separate system prompt section? separate messages with protected markers?)
- How does the main stream decide parallel vs sequential?
- How does the main stream handle partial Impl stream failures in a multi-step plan?

## Milestone 3 — Tribunal (Monitor LLMs)

A separate correction layer. LLMs should not hit the same errors repeatedly.
The tribunal analyzes failures and injects corrective facts into memory.

```text
Impl stream fails ("clang not found") 
  → Monitor LLM analyzes the failure log
  → Produces CorrectiveFact: "clang is not installed on this machine"
  → Fact stored in WorldModel with high weight + temporal decay
  → Next time main stream sees "run clang" — checks corrective facts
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
| M3.4 | Main integration: check corrective facts before spawning Impl. If blocked → tell user why |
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

## LLM Availability & Retry (decided 2026-07-17)

IskIn is useless without an LLM. When the LLM API is unavailable, IskIn halts.

**Retry strategy:**
- 3 retries, base delay 10s + random 0-1s jitter
- Jitter prevents thundering-herd when multiple streams retry simultaneously
- After 3 failures → IskIn halts ALL processing (all streams pause)
- Error goes to log (timestamp, attempt number, status code, error body)
- User sees "LLM unavailable" in Web UI with a **Retry** button
- User clicks Retry → IskIn resumes from where it stopped
- No automatic resume — user decides when to try again

**Rationale:** automatic infinite retry burns tokens, hits rate limits harder,
and the user doesn't know the agent is stuck. Explicit user retry is honest —
"I can't work right now, tell me when to try again."

## See also

- [Interface](interface.md) — how users talk to IskIn (file-based M1, HTTP API M2+)
