# Stream Lifecycle — What a Single Stream Is

Status: ✅ SPECIFIED (2026-07-19). Types live in `iskin_types::stream`.

## Definition

A **stream** is an independent agent loop. It is not a thread, not a coroutine, not a function call.
It is a self-contained agent with its own:

- **Model** — the LLM instance making decisions
- **Transcript** — accumulated history of thoughts, tool calls, tool results, and injected facts
- **Tools** — the set of actions this stream is allowed to perform
- **Constraints** — hard limits on what this stream can do (e.g., Main has no filesystem access)

## Active vs Passive

Every stream is in exactly one of two states:

### Active

The stream is **currently working**. It is:

- Waiting for an LLM response (model is generating tokens)
- Waiting for a tool result (tool call is executing)

In the active state, the stream is consuming resources — it holds an LLM slot, it may hold
filesystem locks, it is actively pushing the work forward.

### Passive

The stream is **idle**. No work is happening. Its transcript and pinned context are preserved
on disk, but nothing runs.

A passive stream wakes up only when **someone else kicks it** — another agent sends it a message.
Once the message arrives, the stream becomes active and processes it.

## The Agent Loop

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
            report to parent
            transition to passive
        else:
            # should not happen — model must always call a tool or finish
            error
```

There is no special sauce. Conversation, Main, Impl — all three are this same loop.
The differences are in **which tools are available** and **what constraints are enforced**.

### Transcript Is Always on Disk

The transcript must be flushed to disk **immediately** on every tool call and every tool result.
Never buffer in memory. Reasons:

1. **Crash recovery** — if the process dies, the stream resumes from its last persisted state.
2. **Other agents can read it** — Main may want to inspect an Impl's transcript while it's running.
3. **Web UI live view** — the WebSocket fan-out reads from disk, not from an in-memory buffer.

This is a hard rule. No deferred writes, no batching, no "flush on sleep."

## Wake and Sleep

A stream does not decide to wake up on its own. It is always kicked by an external event:

| Stream | Wakes on |
|--------|----------|
| Conversation | User message, or Main message |
| Main | Decomposed intent from Conversation, or report from an Impl |
| Impl | Plan step from Main, or clarification response from Main |

A stream decides to sleep **on its own**, after finishing what it was asked to do:

| Stream | Sleeps when |
|--------|-------------|
| Conversation | Waiting for user response, or has reported everything |
| Main | All plans completed or all active plans waiting for user input. Can use `sleep` tool to wait for Impls. |
| Impl | Work done (reports Success/Failure to Main), or escalated (waiting for clarification) |

The `sleep` tool available to Main is special: it is not "do nothing." It means
"transition to passive until any of my children report back." The orchestrator
layer must wake Main when a child Impl sends a message.

## Tool Sets Per Stream

| Tool | Conversation | Main | Impl |
|------|:---:|:---:|:---:|
| SendMessage (to user / to stream) | ✅ | ✅ | ✅ |
| ReadFile | ❌ | ❌ | ✅ |
| WriteFile | ❌ | ❌ | ✅ |
| RunCommand | ❌ | ❌ | ✅ |
| CreatePlan | ❌ | ✅ | ❌ |
| SpawnImpl | ❌ | ✅ | ❌ |
| Sleep (wait for children) | ❌ | ✅ | ❌ |
| Escalate (ask parent for clarification) | ❌ | ❌ | ✅ |

Main cannot touch the filesystem — by design. It must delegate all concrete work to Impl streams.
Conversation cannot work at all — it only decomposes and delegates to Main.

## Persistent Identity

A stream is not ephemeral. Even when passive, it exists on disk:

- Its transcript is a file (or set of files) on disk
- Its pinned context is preserved
- Its `stream_id` (UUID) is stable for the lifetime of the stream

When a new message arrives for a passive stream, the orchestrator:
1. Loads the transcript from disk
2. Appends the incoming message
3. Makes the stream active
4. Runs the agent loop

When the stream sleeps:
1. Flushes the transcript to disk
2. Marks itself passive
3. Notifies the orchestrator: "I'm done for now"

## Difference From a Thread

A thread is an OS construct — a sequence of CPU instructions. A stream is an agent construct —
a sequence of LLM decisions. Threads share memory; streams share messages.

Conflating the two leads to the wrong mental model. An active stream may or may not have a
running thread at any given moment (the LLM call may be waiting on a network response).
A passive stream has zero threads — it's pure data on disk.

## See Also

- [Stream Model](stream-model.md) — the three stream types and how they interact
- [Fact Feed](fact-feed.md) — how facts are injected into stream transcripts
- [LLM & KV-cache](llm-and-cache.md) — transcript compaction rules
