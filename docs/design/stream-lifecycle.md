# Stream Lifecycle — What a Single Stream Is

Status: ✅ SPECIFIED (2026-07-19). Types live in `iskin_types::stream`.

## Definition

A **stream** is a reasoning loop — one of three roles (conversation session, main session, implementation session) inside a
single IskIn process. It is not a separate agent, not a separate process. It runs as an
async task alongside the other streams.

Each stream has its own:

- **Transcript** — accumulated history of thoughts, tool calls, tool results, and injected facts
- **Tools** — the set of actions this stream is allowed to perform
- **Constraints** — hard limits on what this stream can do (e.g., the main session has no filesystem access)

All streams share:

- **WorldModel** — a single in-memory fact store, the source of truth for the entire system.
  This is the foundation of the architecture. No sync protocol, no message-passing
  for facts — every stream reads and writes the same memory immediately.
- **LLM caller** — same provider, separate cache connections per role

## Active vs Passive

Every stream is in exactly one of two states:

### Active

The stream is **currently working**. It is:

- Waiting for an LLM response (model is generating tokens)
- Waiting for a tool result (tool call is executing)

In the active state, the stream holds an LLM slot and is pushing work forward.

### Passive

The stream is **idle**. No work is happening. Its transcript is preserved on disk,
but nothing runs.

A passive stream wakes up only when **another stream sends it a message**.
Once the message arrives, the stream becomes active and processes it.

## The Reasoning Loop

Every stream runs the same fundamental loop:

```
while stream is active:
    model_output = llm.generate(transcript)
    if model_output is a tool call:
        flush transcript to disk immediately    ← NON-NEGOTIABLE
        result = execute_tool(model_output)
        append result to transcript
        flush transcript to disk
    else:
        # model produced a final response — stream decides next state
        if work is done:
            send result message to target stream via tool
            transition to passive
        else:
            # should not happen — model must always call a tool or finish
            error
```

There is no special sauce. conversation session, main session, implementation session — all three are this same loop.
The differences are in **which tools are available** and **what constraints are enforced**.

### Communication Between Streams

Streams communicate by sending each other messages **through tools** — not through
channel primitives. The transport mechanism (tokio channels, files, whatever)
is an implementation detail hidden behind the tool interface.

From a stream's perspective, "send a message to the main session" is a tool call, same as
"write a file" or "run a command." The stream doesn't know or care whether the
message travels through an mpsc channel or a file on disk.

### Transcript Is Always on Disk

The transcript must be flushed to disk **immediately** on every tool call and every tool result.
Never buffer in memory. Reasons:

1. **Crash recovery** — if the process dies, the stream resumes from its last persisted state.
2. **Other streams can read it** — the main session may want to inspect an implementation session's transcript while it's running.
3. **Web UI live view** — the WebSocket fan-out reads from disk, not from an in-memory buffer.

This is a hard rule. No deferred writes, no batching, no "flush on sleep."

## Wake and Sleep

A stream does not decide to wake up on its own. It is always kicked by an external event:

| Stream | Wakes on |
|--------|----------|
| conversation session | User message, or message from the main session |
| main session | Decomposed intent from conversation session, or report from an implementation session |
| implementation session | Plan step from the main session, or clarification response from the main session |

A stream decides to sleep **on its own**, after finishing what it was asked to do:

| Stream | Sleeps when |
|--------|-------------|
| conversation session | Waiting for user response, or has reported everything |
| main session | All plans completed or all active plans waiting for user input. Can use `sleep` tool to wait for implementation sessions. |
| implementation session | Work done (reports to the main session), or escalated (waiting for clarification) |

The `sleep` tool available to the main session is special: it is not "do nothing." It means
"transition to passive until any of my children report back." The orchestrator
layer must wake the main session when a child implementation session sends a message.

## Tool Sets Per Stream

| Tool | conversation session | main session | implementation session |
|------|:---:|:---:|:---:|
| SendMessage (to user / to stream) | ✅ | ✅ | ✅ |
| ReadFile | ❌ | ❌ | ✅ |
| WriteFile | ❌ | ❌ | ✅ |
| RunCommand | ❌ | ❌ | ✅ |
| CreatePlan | ❌ | ✅ | ❌ |
| SpawnImpl | ❌ | ✅ | ❌ |
| Sleep (wait for children) | ❌ | ✅ | ❌ |
| Escalate (ask for clarification) | ❌ | ❌ | ✅ |

The main session cannot touch the filesystem — by design. It must delegate all concrete work to implementation sessions.
The conversation session cannot work on tasks — it only decomposes and delegates to the main session.

**Note:** the tool table describes the *design contract*. In the current code, tool access
is enforced by convention (the main session's code path never calls `tool_executor.execute()`), not by
the type system. Moving to type-level enforcement is future work.

## Persistent Identity

A stream is not ephemeral. Even when passive, it exists on disk:

- Its transcript is a file (or set of files) on disk
- Its stream ID (UUID) is stable for the lifetime of the stream

When a new message arrives for a passive stream, the session orchestrator:
1. Loads the transcript from disk
2. Appends the incoming message
3. Makes the stream active
4. Runs the reasoning loop

When the stream sleeps:
1. Flushes the transcript to disk
2. Marks itself passive
3. The orchestrator stops its async task — nothing runs until the next message

## Stream vs Async Task

A stream is the *logical* construct — a role, a transcript, a set of tools. An async task
is the *runtime* vehicle that runs it. When the stream is active, the async task is running.
When the stream is passive, the async task is parked (blocked on a channel receive) or
doesn't exist at all (for implementation sessions that complete and exit).

The important distinction: a stream's identity and transcript outlive any particular
async task. If the process restarts, the stream is reconstructed from its transcript on
disk and resumes. The async task is disposable — the stream is not.

## See Also

- [Stream Model](stream-model.md) — the three stream types and how they interact
- [Fact Feed](fact-feed.md) — how facts are injected into stream transcripts
- [LLM & KV-cache](llm-and-cache.md) — transcript compaction rules
