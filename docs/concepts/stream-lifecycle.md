# Stream Lifecycle — What a Single Stream Is

Status: ✅ SPECIFIED (2026-07-19). Types live in `iskin_types::stream`.

## Definition

A **stream** is a reasoning loop inside a single IskIn process. It is
not a separate agent, not a separate process. It is a **session** — data +
`run_one_step()`. No persistent async task. No parked thread. Between steps,
the stream is Passive data in the registry.

Full session model: [`session-structure.md`](session-structure.md) §1.0.
Which session types exist is defined by each **stage** (see
[`stream-model.md`](stream-model.md)).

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

There is no special sauce. All session kinds run this same loop.
The differences are in **which tools are available** and **what constraints are enforced**.

### Communication Between Streams

Streams communicate by sending each other messages **through tools** — not through
channel primitives. The transport mechanism (tokio channels, files, whatever)
is an implementation detail hidden behind the tool interface.

From a stream's perspective, "send a message to the main session" is a tool call, same as
"write a file" or "run a command." The stream doesn't know or care whether the
message travels through an mpsc channel or a file on disk.

### Transcript — Memory First, Disk for Recovery

The session transcript is **always in memory** — it is the active working
state of the session. On every message push, it is also flushed to disk
for crash recovery and process restart.

For the full persistence model (flush policy, directory layout, compaction):
see [`session-structure.md`](session-structure.md) §2.

## Wake and Sleep

A stream does not decide to wake up on its own. It is always kicked by an
external message from another stream or from the user.

A stream decides to sleep **on its own**, after finishing what it was asked
to do — work complete, escalated waiting for input, or all children finished.

Specific wake/sleep triggers are defined by each session kind — see the
creating stage's documentation for details.

## Tool Sets Per Stream

Each stream type has a specific set of available tools — defined in
[`tools.md`](../specs/tools/tools.md) §3.2. For stream responsibilities
and constraints (including the "main session never touches the filesystem"
rule), see [`stream-model.md`](stream-model.md).

## Persistent Identity

A stream is not ephemeral. Its session data is always in the registry or on
disk. See [`session-structure.md` §4](session-structure.md#4-session-registry)
for the full registry lifecycle (create, step, escalate, resume, complete).

## Stream vs Async Task

A stream is the **logical** construct — a role, a transcript, a set of tools.
An async task is the **runtime** vehicle that runs one step.

The session model: `Session` (data) + `run_one_step()` (step function).
For the full session data model, transcript, registry, and compaction,
see [`session-structure.md`](session-structure.md).

## See Also

- [Stream Model](stream-model.md) — the three stream types and how they interact
- [LLM & KV-cache](../specs/llm/llm-and-cache.md) — transcript compaction rules
