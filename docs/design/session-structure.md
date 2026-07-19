# Session Structure — What a Session Is, In Memory and On Disk

Status: ✅ SPECIFIED (2026-07-19).
Supersedes: the implicit "list of messages" model from M1/M2.

## 1. What Is a Session?

A session is **the data structure you send to the LLM** plus its backing store.

Conceptually: system prompt → pinned files → messages → LLM API.

### 1.1 In-Memory Structure

```
Session {
    id:                  SessionId,         // unique, persistent
    kind:                SessionKind,       // Conversation | MainSession | Implementation
    state:               SessionState,      // Active | Passive

    // LLM API payload pieces
    system_prompt:       String,            // mutable — changes trigger forced compaction
    pinned_files:        Vec<PinnedFile>,   // injected after system prompt, before messages
    messages:            Vec<Message>,      // the "transcript" — what the LLM sees

    // Persistence
    transcript_dir:      PathBuf,           // sessions/{id}/
    next_msg_seq:        u64,               // monotonic message sequence number
    compaction_count:    u32,               // how many compactions have happened
}
```

### 1.3 System Prompt Is Mutable

The system prompt is **not** fixed for the session lifetime. It can change when:

1. **User updates their system prompt** (via config or UI).
2. **IskIn self-updates** — a new version ships a new system prompt.

When the system prompt changes and the session is mid-transcript, a **forced compaction**
is triggered immediately — even if the token budget has not been exceeded and there
is nothing meaningful to compact. This creates a new transcript file with the updated
system prompt, and every message in the new file is interpreted under the new prompt.

The old transcript files are preserved as history — they were generated under the
old prompt, and that context is immutable. The new prompt governs the new file onward.

This means the first message in `transcript-001` is always `SessionStart`, but for
`transcript-002` it could be either a regular `Compaction` (budget exceeded) or a
`Compaction` with a `"system_prompt_changed"` reason marker.

### 1.4 Message Variants

Every message has a monotonic `seq: u64`. Variants:

| Variant | Origin | Description |
|---------|--------|-------------|
| `System` | Code | The system prompt. Always seq=0. |
| `PinnedContext` | Code | Files injected after system prompt. seq=1..N. |
| `Compaction` | Code | Synthetic: "messages 0–K were compacted into this summary." First message of every transcript file after transcript-001. If caused by system prompt change, includes `reason: "system_prompt_changed"`. |
| `SessionStart` | Code | Hardcoded string for the very first transcript ("session start"). seq=0 of transcript-001 only. |
| `Thinking` | LLM API | Model's chain-of-thought (or reasoning tokens). |
| `ToolCall` | LLM API | Model requests a tool execution. |
| `ToolResult` | Code | Our code executed the tool, here's the result. |
| `Fact` | Code | A fact injected from memory / selector. |

## 2. Transcript Persistence

### 2.1 Directory Layout

```
sessions/
└── {session_id}/
    ├── index.json              # {"latest": "transcript-003.jsonl"}
    ├── transcript-001.jsonl    # session start → compaction
    ├── transcript-002.jsonl    # compaction message → next compaction
    └── transcript-003.jsonl    # current, active file
```

### 2.2 Why Multiple Files?

A single JSONL file would grow indefinitely during long reasoning sessions.
Instead:

1. Write messages to `transcript-N.jsonl` until compaction fires.
2. On compaction: close the current file, create `transcript-(N+1).jsonl`.
3. The first message of each new file is a **Compaction message** summarising
   everything that was in the previous files.

This keeps individual files bounded in size. The compaction message preserves
the semantic summary of the truncated history.

### 2.3 index.json

```json
{
  "latest": "transcript-003.jsonl",
  "total_messages": 142,
  "compactions": 2
}
```

Minimal. Points at the current file. If the session is Passive, the orchestrator
reads `index.json` to find where to resume appending.

### 2.4 Flush Policy

After EVERY push to `messages` (thinking, tool call, tool result, fact, system nudge),
the full transcript is flushed to the current `transcript-N.jsonl` file.
(Implemented: `297bea9`.)

## 3. Compaction

### 3.1 What It Is

Compaction takes the session's `messages` vector and replaces everything above
the keep limit with a single synthetic `Compaction` message.

```
Before compaction (10 messages, keep=4):
  [M0, M1, M2, M3, M4, M5, M6, M7, M8, M9]

After compaction:
  [Compaction("messages 0–5 were: ..."), M6, M7, M8, M9]
```

### 3.2 Rules

1. **Keep limit** (`keep_tokens`): messages from the tail that stay unchanged.
   The keep limit is measured in tokens of the serialised messages, not message count.
2. **Compact everything above the keep limit** into one `Compaction` message.
   The LLM is called to produce the compaction summary text.
   For forced compactions (system prompt change), if there is nothing above
   the keep limit, the compaction range is empty and no LLM call is made.
3. **Compaction creates a new transcript file.** The current file is closed,
   a new file is created, and the `Compaction` message is its first line.
4. **For the very first transcript** (`transcript-001`): before any messages exist,
   the first message is `SessionStart` — a hardcoded string: `"session start"`.
   This exists purely to keep all transcript files uniform in structure
   (every file begins with a synthetic message, then real messages follow).

### 3.3 Why Seq IDs Matter

Every message carries a `seq: u64`. When transcript files are merged:

```
transcript-001: seq 0..49
transcript-002: seq 0(compaction), seq 50..99
transcript-003: seq 0(compaction), seq 100..142
```

The seq IDs allow deduplication: if two files both contain seq 50, it's the same message.
A full reconstruction reads all files, deduplicates by seq, and sorts.

This means you can always reconstruct the **complete** stream of consciousness
from session start to current state — compactions are just annotations on the full history.

### 3.4 When Compaction Fires

Compaction is NOT time-based. It fires when:

1. **Token budget exceeded**: the serialised `messages` vector crosses a
   configurable threshold (`max_transcript_tokens`).
2. **System prompt changed**: user or IskIn update changed the system prompt.
   Compaction fires **immediately** — even if there is nothing to compact
   (keep limit = total messages, compaction range is empty).
   Reason: the old messages were generated under the old prompt; the new
   transcript file must start clean with the new prompt as governing context.
3. **Explicit request**: the LLM calls a `compact` tool (future).

When triggered:
1. The compaction summary is generated (LLM call to summarise the compacted range).
2. A new transcript file is created.
3. `index.json` is updated.
4. The session's in-memory `messages` vector is replaced with the compacted version.
5. The compacted version is flushed to the new file.

When triggered by system prompt change:
1. Skip step 1 if nothing to compact (compaction range is empty).
2. The `Compaction` message carries `reason: Some("system_prompt_changed")`.
3. The new transcript file uses the updated system prompt.

## 4. Session Registry

### 4.1 What It Is

A global `HashMap<SessionId, Arc<RwLock<Session>>>` held by the orchestrator.

- **Adding/removing sessions** does not affect other sessions.
- Sessions hold their own data internally — the registry only holds pointers.
- The orchestrator can iterate, find by ID, spawn, or drop sessions.

### 4.2 Lifecycle

| Operation | What happens |
|-----------|-------------|
| Create | Insert into registry, emit `StreamCreated`, session is Active |
| Run | Session's messages grow, transcript flushes |
| Compaction | Session's messages are compacted, new transcript file |
| Escalate | Session goes Passive, remains in registry |
| Resume | Message injected, session goes Active, continues |
| Complete | Session removed from registry, transcript dir kept for history |
| Timeout (Passive) | Garbage-collected: removed from registry, dir archived |

### 4.3 Why Pointers Not Values

If the registry owned session values, borrowing a session for mutation would
lock the entire registry. With `Arc<RwLock<Session>>`, each session is independently
lockable — one session flushing transcript to disk does not block another session's
LLM call.

## 5. Integration with the Stream Model

### 5.1 Each Stream IS a Session

The three streams from `stream-model.md` are three sessions in the registry:

| Stream | SessionKind | Lifetime |
|--------|-------------|----------|
| conversation session | Conversation | Singleton, lives forever |
| main session | MainSession | Singleton, lives forever |
| implementation session | Implementation | Created per plan leaf, removed on completion or GC |

### 5.2 Tools Are Messages

Tool calls and tool results are message variants within a session's transcript.
When Main wants to spawn an Impl, it calls a tool. The tool's result (the Impl's
final report) appears as a `ToolResult` in Main's transcript.

### 5.3 Active/Passive in the Registry

- **Active**: the session's async task is running. The LLM is being called or a
  tool is executing.
- **Passive**: the session is in the registry but its task is not running.
  It waits for a message to wake it up.

## 6. File Format

### 6.1 transcript-N.jsonl

One JSON object per line. Each line is a `Message`:

```jsonl
{"seq":0,"variant":"SessionStart","text":"session start","ts":"2026-07-19T00:00:00Z"}
{"seq":1,"variant":"Thinking","text":"Let me think about this...","ts":"2026-07-19T00:00:01Z"}
{"seq":2,"variant":"ToolCall","tool":"ReadFile","args":{"path":"src/main.rs"},"ts":"2026-07-19T00:00:02Z"}
{"seq":3,"variant":"ToolResult","tool":"ReadFile","ok":true,"output":"fn main() {...}","ts":"2026-07-19T00:00:03Z"}
```

### 6.2 index.json

```json
{
  "latest": "transcript-003.jsonl",
  "total_messages": 142,
  "compactions": 2
}
```

## 7. Migration from M2

### Current state (M2)
- Transcript is `Vec<TranscriptEntry>` in `iskin_types`
- Persisted as a single blob at session termination (now: every tool call after `297bea9`)
- No compaction
- No message sequence IDs
- No session registry — sessions are function calls, not persistent objects

### Target state (M3)
- `Vec<Message>` with monotonic seq IDs
- Multiple transcript files with compaction rotation
- `SessionRegistry` in orchestrator
- Sessions as long-lived objects in memory
- Compaction in LLM loop when token budget exceeded

### Migration path
1. Add `SessionRegistry` to orchestrator, migrate Conversation and Main to be registry-resident
2. Add `Session` struct with system prompt, pinned files, messages, seq counter
3. Add `Message` enum with seq IDs
4. Implement multi-file transcript persistence with `index.json`
5. Implement compaction mechanics
6. Make Implementation sessions registry-resident and resumable (task #3)

## 8. Open Questions

- **Compaction summary**: LLM-generated? Or deterministic (first N chars of each compacted message)?
- **Passive session timeout**: how long before GC? Configurable per session kind?
- **Session disk cleanup**: when are completed session directories deleted?
- **Memory pressure**: how many simultaneous sessions? How many messages per session before compaction?
