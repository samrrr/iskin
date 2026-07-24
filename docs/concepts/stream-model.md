# Stream Model — How IskIn Works

Status: ✅ IMPLEMENTED (M2.3–M2.9, complete 2026-07-17).
Stream execution: `run_one_step()` model (M3+, `session-structure.md`).
Planning: replaced by [multi-stage architecture](../specs/planning-architecture.md).

## Agent Identity

IskIn is a **single system, single process**. Three reasoning streams — conversation session, main session, implementation session —
run inside one process. There are no agent boundaries.

**Shared memory is the foundation.** All streams share one `WorldModel` — a single
source of truth. This is NOT a bug or a shortcut — it is the architectural cornerstone.
Separate agents with separate memory would need to synchronise through messages,
introducing latency and inconsistency. Shared memory means every stream sees the same
state immediately, with no sync protocol.

Streams communicate through tools — sending each other messages. The transport mechanism
is an implementation detail and irrelevant to the architecture.
What matters: they share memory, they exchange messages, they have different roles.

One conversation session. No parallel chats yet — not needed.

## Streams Are Sessions

Every stream is a **session** — data + `run_one_step()`. No persistent async tasks,
no parked threads. Between steps, the session is Passive data in the registry.
See [`session-structure.md`](session-structure.md) §1.0 for the full model.

Session states:

- **Active** — `run_one_step()` is executing. Waiting for an LLM response or a tool result.
- **Passive** — idle. Data in registry. Wakes only when another stream sends it a message.

Full lifecycle: [`stream-lifecycle.md`](stream-lifecycle.md).

## Streams Think on Transcripts (decided 2026-07-18)

Every stream works on an **accumulated transcript** of its own messages:
thinking, tool calls, tool results, and system messages.
Without its action history the model loops,
re-trying things it just did. The model receives the transcript compacted
from the top (pinned context intact); the Web UI shows the full chat.

## Three Session Types

### 1. conversation session

The dialogue with the user. The user says what they want. IskIn responds.

**Wakes on:** a user message, or a message from the main session.

**Sleeps when:**
- Waiting for a user response.
- Has reported everything needed — all work done.

- Only 1 conversation session (for now)
- Read/write: receives user messages, sends replies
- Delegates to the main session — uses its own LLM to classify intent and ask clarifying questions

### 2. main session

The control stream. **Never executes actions.** Has no ability to read files, write files, or run commands.

**Sleeps only when:** all plans are completed, or all active plans are waiting for user input.
Can also invoke a **sleep tool** to wait while implementation sessions finish their work.

Responsibilities:
- Receives intent from the conversation session
- Runs the planning pipeline (Stages 0–5, see [`planning-architecture.md`](../specs/planning-architecture.md))
- Stage 4: orchestrates implementation sessions to execute plan items
- Receives reports from implementation sessions
- Decides: plan succeeded → report to user; plan failed → analyze why → report to user

**Critical constraint:** the main session cannot touch the filesystem. It only manages. If an implementation session reports "clang not found", the main session must tell the user — it cannot install clang itself.

### 3. implementation session

A worker session that executes a single piece of a plan. Separated from the main session so that
the main session can focus on the logic of solving the problem without diving into the details.

Typical duration: **1–20 minutes** of active work.

The implementation session receives a plan item — what to do — and works autonomously.
If something is unclear or isn't working, it flags `need info` for the orchestrator.

- **System pre-fills context with the needed files and data** at creation time
- **This context is pinned at the TOP of the context window**
- **It CANNOT be forgotten or lost during context compaction**
- The implementation session is given: goal, file paths, relevant project context
- It works, then reports back: "done" or "failed, here's why"

This is fundamentally different from a normal agent chat loop where compaction can push old messages out. The implementation session's initial context is immutable — the system guarantees it stays.

## See also

- [Interface](../specs/user-interface.md) — how users talk to IskIn
- [LLM & KV-cache](../specs/llm-and-cache.md) — why transcripts are append-only and how compaction must behave
- [Session Structure](session-structure.md) — data model, transcript, registry
- [Stream Lifecycle](stream-lifecycle.md) — active/passive, wake/sleep, tool sets
