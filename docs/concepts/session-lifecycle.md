# Session Lifecycle — Running and Idle

Status: ✅ SPECIFIED (updated 2026-08-26 for the self-contained session model).

## Definition

A **session** is a self-contained reasoning unit inside a single IskIn
process: its own transcript, system prompt, tool set, and runtime
dependencies (LLM caller + callbacks). It is **not** a separate process and
**not** a long-lived task. A session is shared behind
`Arc<RwLock<Session>>` in the registry; between steps it is idle data.

Full data model: [`session-structure.md`](session-structure.md).
Which session types exist is defined by each **stage** (see
[`session-model.md`](session-model.md)).

## State — `SessionState { Running, Idle }`

A session is in exactly one of two states:

### Running

A **runner** is active. The session is:

- Waiting for an LLM response, or
- Executing a tool call.

### Idle

No runner is active. The transcript is on disk, but nothing runs.

An idle session starts when a message is delivered via `send_message` —
that atomically flips it to `Running` and spawns its one-shot runner.
A session created `Running` (e.g. a generation session) starts immediately
when inserted into the registry.

## The Runner — one-shot, single exit point

Every session runs the same loop:

```
async fn run_runner(arc) {
    loop {
        match run_one_step(&arc).await {
            Continue => {}                       // non-terminal tool → feed back
            Complete => {
                if pending_messages.is_empty() {
                    state = Idle; return;        // ← single exit point
                }
                // new messages arrived → loop again
            }
        }
    }
}
```

`run_one_step` performs one LLM call → tool execution → continuation
decision. The runner terminates when the session goes idle; a new runner is
spawned by the next `send_message`.

## Message Delivery — `send_message`

A session receives messages from the user (via the API) or from a stage.
`send_message` queues the message and — under one lock — starts the runner
if the session is idle. There is no mailbox actor and no channel: the
`pending_messages` queue + `Running`/`Idle` state is all the concurrency
the session needs.

The invariant:

> If `pending_messages` is non-empty, a runner is alive or is about to start.

## Dialogue vs Internal — `SessionMode`

- `Dialogue` — talks to the user; a text-only reply is a valid "done,
  waiting for the user" exit.
- `Internal` — no user dialogue; completion is signalled only by a
  terminal tool (`should_stop = true`). A text-only reply is an anomaly:
  the session feeds back "remember your Goal, continue until completion"
  and retries (capped).

## Transcript — Memory First, Disk for Recovery

The transcript is always in memory (the active working state) and flushed
to disk on every push. Full persistence model: see
[`session-structure.md`](session-structure.md).

## Tool Sets Per Session

Each session type has a specific set of available tools, set by the stage
code at creation time. See [`tools.md`](../specs/tools/tools.md).

## Persistent Identity

A session is not ephemeral. Its data is always in the registry or on disk.
See [`session-structure.md`](session-structure.md) for the registry lifecycle.

## Session vs Runner

A session is the **logical** construct — a role, a transcript, a set of
tools, its runtime deps. The **runner** is the short-lived task that
executes one or more steps and then exits. A session never owns a
long-lived thread.

## See Also

- [Session Model](session-model.md) — session types, transcripts
- [LLM & KV-cache](../specs/llm/llm-and-cache.md) — transcript compaction rules
