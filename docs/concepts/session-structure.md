# Session Structure — What a Session Is, In Memory and On Disk

Status: ✅ SPECIFIED (updated 2026-08-26 for the self-contained session model).

## 1. What Is a Session?

**A session is a self-contained reasoning unit.** It owns:

- **Data** — the transcript (`messages`), the system prompt, pinned context,
  and persistence metadata (`next_message_index`, `transcript_file_index`).
- **Runtime dependencies** — the LLM caller, the tool registry, and two
  callbacks (`on_complete`, `on_tool`), attached at construction via
  `.with_runtime(...)`.
- **A mode** — `Dialogue` (talks to the user) or `Internal` (no user dialogue).

```rust
Session::new(id, kind, state, mode)          // data-only
    .with_runtime(llm, tools, on_complete, on_tool)  // runtime deps
```

The session is shared behind `Arc<tokio::sync::RwLock<Session>>` in the
`SessionRegistry`. A session never runs on its own: work is driven by a
**one-shot runner** that the session spawns itself when needed.

## 2. State and Mode

### 2.1 `SessionState { Running, Idle }`

A session is in exactly one of two states:

- **`Running`** — a runner is active, processing messages.
- **`Idle`** — no runner; the session waits for the next message.

State lives in `RunState` (a `std::Mutex`, readable synchronously from any
thread) alongside the pending-message queue:

```rust
struct RunState {
    pending_messages: Vec<MessageVariant>,
    state: SessionState,
    text_only_violations: u32,   // Internal-only anomaly counter
}
```

### 2.2 `SessionMode { Dialogue, Internal }`

The mode decides whether a text-only LLM reply is a valid exit:

| Mode | Text-only reply |
|------|-----------------|
| `Dialogue` | valid — "done, waiting for the user" |
| `Internal` | anomaly — the LLM forgot its terminal tool |

`Internal` sessions (generation, review, fix) have no user to talk to; they
must finish by calling a **terminal tool** (`should_stop = true`). A text-only
reply there triggers a feedback message ("remember your Goal, continue until
completion, call your completion tool") and a retry, capped at
`MAX_TEXT_ONLY_RETRIES` (100).

The mode is persisted in `index.json` and read back on load (no inference
from the kind string).

## 3. Execution — `send_message` + one-shot runner

### 3.1 `send_message` — atomic queue + check-and-spawn

```rust
pub fn send_message(&self, variant: MessageVariant) {
    let mut g = self.run_state.lock()...;
    g.pending_messages.push(variant);           // 1. enqueue

    if g.state == Running { return; }           // 2. runner alive → it will see it
    g.state = Running;                          // 3. mark BEFORE spawn

    if let (Some(arc), Some(handle)) = (self_weak.upgrade(), self.handle) {
        handle.spawn(run_runner(arc));          // 4. spawn — still under the lock
    } else {
        g.state = Idle;                         // data-only session → roll back
    }
}
```

The push, the state check, and the spawn all happen under the **same
`std::Mutex`**, so concurrent senders can never spawn two runners. This is the
invariant:

> **If `pending_messages` is non-empty, a runner is alive or is about to start.**

### 3.2 `run_one_step` and `StepOutcome`

One step = one LLM call → tool execution → continuation decision:

```rust
enum StepOutcome { Continue, Complete }
async fn run_one_step(&Arc<RwLock<Session>>) -> StepOutcome
```

- `Continue` — a non-terminal tool result must be fed back, or new messages
  arrived.
- `Complete` — a terminal tool fired, or (dialogue) a text-only reply.

Tool execution happens **outside** the session write-lock (the lock is held
only across short pushes); tools run sequentially.

### 3.3 `run_runner` — one-shot, single exit point

```rust
async fn run_runner(arc: Arc<RwLock<Session>>) {
    loop {
        match run_one_step(&arc).await {
            Continue => {}
            Complete => {
                let mut g = arc.run_state.lock()...;
                if g.pending_messages.is_empty() {
                    g.state = Idle;
                    return;                     // ← single exit point
                }
                // else: new messages arrived → loop again
            }
        }
    }
}
```

The runner terminates when the session goes idle. A new runner is spawned by
the next `send_message`, or by `SessionRegistry::insert` for a session created
`Running` (generation starts immediately).

## 4. In-Memory Structure

```
Session {
    id:                 SessionId,
    kind:               SessionKind,       // opaque type tag — defined by the stage
    mode:               SessionMode,       // Dialogue | Internal

    // LLM payload
    system_prompt:      String,
    pinned_data:        Vec<PinnedData>,
    messages:           Vec<Message>,

    // Persistence
    next_message_index: u64,
    transcript_file_index: u64,
    compaction_count:   u64,

    // Concurrency (§3)
    run_state:          std::sync::Mutex<RunState>,

    // Self-spawn plumbing
    self_weak:          Option<Weak<RwLock<Session>>>,   // set by registry.insert
    handle:             Option<tokio::runtime::Handle>,  // captured in with_runtime

    // Runtime deps (None for data-only sessions)
    llm:                Option<Arc<dyn LlmCaller + Send + Sync>>,
    tools:              Option<Arc<ToolRegistry>>,
    on_complete:        Option<Arc<dyn Fn() + Send + Sync>>,
    on_tool:            Option<Arc<dyn Fn(&str) + Send + Sync>>,
}
```

LLM API call layout: `system_prompt → pinned_data → messages`, plus the tool
list passed via the function-calling `tools` array (not inlined in the prompt).

## 5. Message Variants

Every message has a monotonic `index: u64`. Variants:

| Variant | Origin | Description |
|---------|--------|-------------|
| `System` | Code | Synthetic system-level message (goal, instructions, internal state). |
| `User` | Code | A user message. |
| `ModelThinking` | LLM | Chain-of-thought (`reasoning_content`). Emitted as a separate block before the model's response. |
| `ModelToolCalls` | LLM | The model called one or more tools (`text` + `tool_calls`). |
| `ModelMessage` | LLM | The model replied with plain text, no tools. |
| `Tool` | Code | Legacy text-based tool content. |
| `Compaction` | Code | Synthetic compaction marker at the head of each transcript file. |
| `ToolResult` | Code | Result of a tool execution; `ok: false` = rejected before execution. |

## 6. Pinned Data

`pinned_data` is immutable context injected between the system prompt and the
messages. It survives compaction (compaction only touches `messages`):

```rust
pub enum PinnedDataKind { Plan, FileContent, Instruction }
```

## 7. Transcript Persistence

### 7.1 Directory Layout

```
{storage}/sessions/{session_id}/
├── index.json              # kind, mode, state, system_prompt, latest, pinned, compaction_count
├── transcript-000.json     # { "messages": [Compaction("session start"), …] }
├── transcript-001.json     # { "messages": [Compaction(summary), …] }
└── …
```

Every push to `messages` flushes the transcript immediately (`push_and_persist`).

### 7.2 index.json

```json
{
  "kind": "implementation",
  "mode": "internal",
  "state": "running",
  "system_prompt": "…",
  "latest": "transcript-001.json",
  "pinned_data": [],
  "compaction_count": 1
}
```

## 8. Compaction

Compaction replaces everything above the keep limit with a single
`Compaction` message, increments `transcript_file_index`, and writes a new
transcript file. It creates a **new** `Session` value and atomically replaces
the old one (`*lock = new_session`), keeping the `Arc<RwLock<Session>>`
pointer unchanged. Runtime deps (`llm`/`tools`/callbacks) and the self-spawn
plumbing are **not** carried over to the compacted value (a compacted session
is data-only).

## 9. Session Registry

```rust
pub struct SessionRegistry {
    sessions: HashMap<SessionId, Arc<RwLock<Session>>>,
}
```

The registry is type-agnostic: it sees `SessionKind` as an opaque tag. On
`insert`, it wires the session's `self_weak` back-reference (so `send_message`
can upgrade to the owning `Arc`) and starts the runner if the session was
created `Running`.

## 10. Callbacks

- `on_complete` — fires exactly once, when a terminal tool (`should_stop`)
  runs. Stages use it to signal stage advancement.
- `on_tool` — fires for every executed tool (per-tool side effects, logging).

## 11. Open Questions

- Compaction summary is a deterministic placeholder until LLM summarisation is
  wired.
- Idle-session timeout / disk cleanup for completed sessions.
