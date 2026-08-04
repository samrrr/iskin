# Session Structure — What a Session Is, In Memory and On Disk

Status: ✅ SPECIFIED (2026-07-19).
Supersedes: the implicit "list of messages" model from M1/M2.

## 1. What Is a Session?

**A session is just data.** It has no async task, no mailbox, no actor loop.
It is the serialisable state you load from disk and pass to the step function.

### 1.0 Session = Data + Step Function

```
Session (struct)
  → run_one_step(&mut session, &shared) → StepResult
```

A session owns no process. It never «runs» on its own. Execution is external:
the orchestrator calls `run_one_step()` once, the function does one LLM call +
one tool execution + one transcript push, and returns:

- `StepResult::Continue` — more work to do, call again
- `StepResult::Success` / `Failure` — terminal, session done
- `StepResult::Escalated` — needs user input, session stops (is_running = false).

Between steps, there is nothing running. No thread is blocked, no channel is waited on.
The session sits in `SessionRegistry` as an `Arc<RwLock<Session>>` — pure data.

**Why this matters:**

- Escalation is trivial. The step function returns `StepResult::Escalated`. The session
  data is saved to disk (it already is, after every push). Nothing to park, no channels
  to set up. When the user responds, push their message into the transcript, call
  `run_one_step()` again — same function, same data, next step.

- Resume is not special. It's the same `run_one_step()` call, just on a transcript that
  now has a user message appended. No «continuation mode», no new session id, no
  different code path.

- Crash recovery is free. The session is on disk. Restart the process, load the session,
  call `run_one_step()`. The LLM sees the last tool result and the user message, and
  continues.

### 1.0a Inbox — Concurrency Control

A session can receive messages from other sessions while `run_one_step()`
is executing. The **inbox** guarantees exactly one worker runs at a time
and no message is lost. This mechanism is **not negotiable** — it is the
only safe way to share a session between threads.

```rust
struct RunState {
    /// Messages sent by other sessions while this one is busy.
    pending_messages: Vec<Message>,
    /// Whether a run_one_step() is currently executing.
    is_running: bool,
}
```

**Sender (other session wants to deliver a message):**

```rust
lock(session.run_state);
pending_messages.push(msg);
if !is_running {
    is_running = true;
    spawn_worker();          // on a separate thread
}
unlock(session.run_state);
```

**Worker (run_one_step, end of each step):**

```rust
lock(session.run_state);
    transcript.push(result);

    // Capture whether messages arrived DURING this step.
    let had_pending_before = !pending_messages.is_empty();
    transcript.extend(pending_messages.drain(..));

    // Stop ONLY if the session signalled terminal AND no messages
    // arrived while we were working. Incoming messages take priority
    // over terminal status.
    let stop = result.is_terminal() && !had_pending_before;
    if stop {
        is_running = false;
    }
unlock(session.run_state);

if !stop {
    spawn_worker();
}
```

**Why this order cannot change:**

1. `transcript.push(result)` runs first so the worker's own work is always
   recorded before foreign messages.
2. `had_pending_before` captures messages that arrived while the worker
   was busy — if any exist, the session continues even if `result` is
   terminal.
3. `is_running = false` and the check is under one lock — no thread can
   observe a gap between them.
4. The worker spawns the next worker **outside** the lock so the lock is
   never held across an LLM call or tool execution.

### 1.1 Conceptual Model

A session is a persistent **stream of consciousness** — a sequence of messages flowing
from session start to the current moment. Each message is either:

- **From the model** — thinking or a tool call (LLM API output)
- **From the system** — tool results, compaction markers (our code)

The session records EVERYTHING: system prompt, pinned context, every thought,
every tool call, every tool result — both successful and rejected. This is the
**full transcript** — the complete history of the session's reasoning.

Conceptually it's a single continuous log. On disk it's split into multiple files
to bound individual file sizes, but semantically it's one stream. Message indices
allow reconstructing the full stream from any set of transcript files.

When the model calls a tool incorrectly, the rejection IS recorded in the transcript —
the model sees what went wrong and why, and self-corrects. Nothing is silently dropped.

The system prompt is NOT fixed — it can change mid-session (user update, IskIn update).
When it does, a forced compaction creates a new transcript file. Old files are immutable
history (generated under the old prompt), new files are governed by the new prompt.

### 1.2 In-Memory Structure

```
Session {
    id:                  SessionId,
    kind:                SessionKind,       // opaque type tag — defined by the creating stage

    // LLM API payload
    system_prompt:       String,            // mutable — changes trigger forced compaction
    pinned_data:         Vec<PinnedData>,   // immutable context: plans, files, instructions
    messages:            Vec<Message>,      // the transcript

    // Concurrency (see §1.0a — non-negotiable)
    run_state:           Mutex<RunState>,   // pending_messages + is_running

    // Persistence (path: storage/state/sessions/{session_id}/)
    next_message_index:  u64,              // index of the NEXT message
    transcript_file_index: u64,            // current transcript file (0, 1, 2...)
}
```

LLM API call layout:
```
system_prompt → pinned_data → messages
```

The system prompt and pinned data are passed to the LLM API as the first messages
in the prompt array, followed by the actual `messages` transcript.

### 1.3 Message Variants

Every message has a monotonic `index: u64`. Variants:

| Variant | Origin | Description |
|---------|--------|-------------|
| `System` | Code | Synthetic message. First in every transcript file — contains the **system prompt** active when this file was written. Also used for goals, instructions, and internal state. |
| `Compaction` | Code | Second message in every transcript file. transcript-000: `"session start"`. transcript-N (N>0): compaction summary. |
| `Model` | LLM API | Model's response — carries `content` (text or tool call), `reasoning_content` (chain-of-thought, when thinking mode is on), and optional `tool_calls`. A single variant, not split — mirrors the DeepSeek API wire format where `reasoning_content` travels with the same assistant message. |
| `ToolResult` | Code | Result of tool execution. `ok: false` → call was REJECTED before execution (unknown tool, missing required args, extra args, type mismatch). `error` field tells the model exactly what was wrong so it can self-correct on the next turn. |

Note: `SessionStart` is NOT a separate variant. It is simply a `Compaction` with text `"session start"`. Every transcript file starts with two headers: `System(system_prompt)` followed by `Compaction(marker)`. The `System` header makes each file self-describing — you know which prompt was active without consulting `index.json`.

### 1.4 Pinned Data

`pinned_data` is immutable context injected between system prompt and messages.
It survives compaction — compaction only touches `messages`, never `pinned_data`.

Three kinds:

1. **Plan** — for execution sessions, the plan step to execute is injected
   as the FIRST pinned data item. This guarantees the plan is never forgotten.
2. **FileContent** — file contents loaded at session creation.
3. **Instruction** — arbitrary text directives.

```rust
pub struct PinnedData {
    pub kind: PinnedDataKind,
    pub content: String,
}

pub enum PinnedDataKind {
    Plan,
    FileContent,
    Instruction,
}
```

### 1.5 System Prompt Is Mutable

The system prompt can change when:

1. User updates their system prompt (via config or UI).
2. IskIn self-updates — a new version ships a new system prompt.

When the system prompt changes mid-session, a **forced compaction** is triggered
immediately — even if the token budget has not been exceeded. This creates a new
transcript file with the updated prompt. Old transcript files are preserved as
immutable history (generated under the old prompt).

### 1.6 Error Tool Calls

When the model calls a tool incorrectly, the call is rejected BEFORE execution
through a 5-stage validation pipeline. A `ToolResult { ok: false, error: "..." }`
is pushed to the transcript so the model can self-correct.

Full validation stages and error format: see [tools.md §2](../specs/tools/tools.md#2-tool-call-validation).

## 2. Transcript Persistence

### 2.1 Directory Layout

```
storage/state/sessions/{session_id}/
├── index.json              # current metadata (prompt, latest file, pinned)
├── transcript-000.json     # { "messages": [System(prompt), Compaction("session start"), …] }
├── transcript-001.json     # { "messages": [System(prompt), Compaction(summary), …] }
└── transcript-002.json     # { "messages": [System(prompt), Compaction(summary), …] }
```

### 2.2 File Format — Self-Describing Transcript Files

A single JSONL file would grow indefinitely. Instead:

1. Write messages to the current `transcript-N.json`.
2. On compaction: close current file, increment `transcript_file_index`,
   open `transcript-(N+1).json`.
3. **Every transcript file starts with two header messages:**
   - A `System` message containing the **system prompt** active when this file was written.
   - A `Compaction` message: `"session start"` for transcript-000, or a compaction
     summary for transcript-N (N > 0).

This makes each file **self-describing** — you can determine which system prompt
was active without consulting `index.json`. This matters because prompt changes
trigger forced compaction, so different transcript files can have different prompts.

```
transcript-000.json:
  { "messages": [
    {"variant":{"type":"system","text":"SYSTEM_PROMPT: You are a helpful assistant."}},
    {"variant":{"type":"compaction","text":"session start"}},
    ...messages...
  ]}

transcript-001.json:  ← new prompt after user update
  { "messages": [
    {"variant":{"type":"system","text":"SYSTEM_PROMPT: You are a grumpy assistant."}},
    {"variant":{"type":"compaction","text":"Compacted 50 messages (indices 0–49). Transcript continues at message 50."}},
    ...messages...
  ]}
```

### 2.3 index.json

```json
{
  "kind": "implementation",
  "state": "is_running",
  "system_prompt": "You are a grumpy assistant.",
  "latest": "transcript-001.json",
  "pinned_data": [...],
  "compaction_count": 1
}
```

`system_prompt` here is the **current** value — a cache for runtime lookup.
The authoritative prompt for each file is the `System` header inside the file itself.
`index.json` holds the latest so readers don't need to open the transcript file
just to find the active prompt.

### 2.4 Flush Policy

After EVERY push to `messages`, the full transcript is flushed to the current
transcript file (implemented: `297bea9`).

## 3. Compaction

### 3.1 What It Is

Compaction takes the session's `messages` vector and replaces everything above
the keep limit with a single synthetic `Compaction` message.

```
Before (10 messages, keep=4):
  [M0, M1, M2, M3, M4, M5, M6, M7, M8, M9]

After:
  [Compaction("messages 0–5 were: ..."), M6, M7, M8, M9]
```

### 3.2 Rules

1. **Keep limit** (`keep_tokens`): messages from the tail that stay unchanged.
   Measured in tokens, not message count.
2. **Compact everything above the keep limit** into one `Compaction` message.
   The summary text is generated by an **explicit LLM call**: the messages
   being compacted are passed to the model with a summarization prompt, and
   the model's response becomes `Compaction.text`. This is a separate LLM
   inference (one extra call per compaction), not a deterministic template
   or truncation. The current code uses a deterministic placeholder
   (`"Compacted N messages (indices ...)"`) until LLM integration is wired.
3. **Compaction creates a new transcript file.** Current file closed, new file
   created. The new file starts with `System(prompt)` then `Compaction(summary)`.
4. **Every transcript file begins with two headers:** first a `System` message
   containing the active system prompt, then a `Compaction` message.
   `transcript-000` gets `Compaction("session start")`; later files get
   a compaction summary. This keeps all files uniform and self-describing.

### 3.3 When Compaction Fires

1. **Token budget exceeded** — `messages` crosses `max_transcript_tokens`.
2. **System prompt changed** — forced immediately, even if nothing to compact.
3. **Explicit request** — LLM calls `compact` tool (future).

### 3.4 Atomic Replacement

Compaction creates a **new** `Session` struct and atomically replaces the old one:

```rust
let new_session = Session {
    transcript_file_index: old.transcript_file_index + 1,
    messages: compacted_messages,
    ..old.clone()  // id, kind, state, system_prompt, pinned_data unchanged
};
let mut lock = session_ptr.write().await;
*lock = new_session;  // Arc stays, inner value replaced
```

The `Arc<RwLock<Session>>` pointer in the registry is unchanged — all holders
see the new data on their next `read()`. Old transcript files on disk are preserved.

### 3.5 Message Index Deduplication

Every message has `index: u64`. When merging transcript files:

```
transcript-000: System(prompt), Compaction("session start"), messages 1..49
transcript-001: System(prompt), Compaction(summary), messages 50..99
transcript-002: System(prompt), Compaction(summary), messages 100..142
```

The indices allow deduplication — same index = same message. Full reconstruction:
read all files, deduplicate by index, sort. Header messages (System + Compaction)
are preserved at the start of each segment.

## 4. Session Registry

### 4.1 What It Is

```rust
pub struct SessionRegistry {
    sessions: HashMap<SessionId, Arc<RwLock<Session>>>,
}
```

Pointers, not values — each session is independently lockable.

The registry is **type-agnostic**. It does not know or care what kind of
session each entry is. Session types are defined and owned by the **stage**
that creates them:

- Each planning stage (0–5) defines its own session kinds internally —
  the registry only sees `SessionKind` as an opaque tag.
- A stage sets a session's `kind`, `system_prompt`, and `tools` at creation time.
- No global enum lists all possible session types — stages are free to
  define whatever kinds they need.

### 4.2 Current Session

At any moment, one session is designated as the **current session** — the
one the WebUI displays and routes user input to:

```rust
pub struct SessionRegistry {
    sessions: HashMap<SessionId, Arc<RwLock<Session>>>,
    current: Option<SessionId>,  // ← user input goes here
}
```

**User input routing:**

- User messages are delivered to `current` — added via the inbox
  mechanism (§1.0a). If the session is idle (`is_running = false`),
  the delivery itself spawns the worker.
- The active stage sets `current` when it wants to interact with the user.
- During Stage 0: `current` = the dialogue session.
- During Stage 1: user selects a strategy by clicking, not by typing.
  No session is `current` — the UI sends the choice as a structured
  event, not a text message.
- During Stage 4: `current` = the orchestrator session when the
  orchestrator needs user input.

**No session is current when the agent is working autonomously** —
input is buffered by the UI until a session becomes current again.

### 4.3 Lifecycle

All state transitions happen by calling `run_one_step()` and checking the result.
No session ever owns a long-lived OS thread or async task.

| Operation | What happens |
|-----------|-------------|
| Spawn | Insert into registry, emit `StreamCreated`, is_running = true, worker starts immediately with the given system prompt and tools |
| Step | `run_one_step()`: LLM call → tool exec → transcript push. Atomic flush after each push. |
| Continue | Step returned non-terminal or pending messages exist → spawn next worker |
| Escalate | Step returned `Escalated` → is_running = false, session saved to disk. **No thread is parked.** |
| Resume | User message pushed into transcript → is_running = true, worker spawned. |
| Compaction | New Session replaces old, `transcript_file_index` increments. Flush to disk. |
| Complete | Step returned terminal with no pending → is_running = false. Session kept for history. |

### 4.4 Session Startup — System Prompt & Tool Injection

When a stage creates a session, it provides:

1. **System prompt template** — a markdown document with a `{TOOLS}`
   placeholder. The template describes the session's role, rules, and
   expected output format. It does NOT list specific tools.
2. **Tool set** — a list of `Tool` structs the session can use. Each tool
   carries its own description: name, what it does, its arguments (which
   are required vs optional), and argument types.

At startup, the session runtime:

1. Takes each tool from the set.
2. Generates a self-describing text block for it — the tool "introduces
   itself" to the LLM: what it does, its arguments, which are required,
   which are optional, argument types.
3. Concatenates all tool descriptions into one block.
4. Substitutes the block into the `{TOOLS}` placeholder in the system
   prompt template.

The result is the **final system prompt** — sent to the LLM as the first
message of the session. The stage code never writes this final prompt;
it only provides the template and the tool set.

```
Stage code provides:
  ┌─────────────────────────┐
  │ System prompt template  │  "You are X. {TOOLS}"
  │ Tool set                │  [read, write, edit, ...]
  └────────┬────────────────┘
           │
           ▼
  ┌─────────────────────────────────────┐
  │ Session runtime                     │
  │                                     │
  │  For each tool:                     │
  │    tool.describe() → text block     │
  │                                     │
  │  Substitute into {TOOLS}:           │
  │    "You are X.                      │
  │     Available tools:                │
  │     - read(path) — read a file.     │
  │       path (required): file path.   │
  │       offset (optional): start line.│
  │     - write(path, content) — ..."   │
  └─────────────────────────────────────┘
           │
           ▼
  Final system prompt → LLM
```

This means:
- A tool is self-documenting — adding a new tool to the registry
  automatically generates its description for the LLM.
- The system prompt template never hardcodes tool names.
- Different sessions get different tool sets from the same template.

## 5. Open Questions

- **Compaction summary**: LLM-generated, via an explicit LLM call with a
  summarization prompt (decided, not yet implemented).
- **Idle session timeout**: how long before GC a session with is_running = false?
- **Session disk cleanup**: when to delete completed session directories?
