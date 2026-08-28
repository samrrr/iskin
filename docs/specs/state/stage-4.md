# Stage 4 — Plan Execution

Status: 📋 DESIGN (2026-07-21, updated 2026-08-26 for the self-contained session model).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage4-flow.html](stage4-flow.html).

## Purpose

Execute the verified plan item by item. The orchestrator session and each
impl session are both **self-contained sessions** (see
[session-structure.md](../../concepts/session-structure.md)).

## Input

The plan directory from Stage 3 (`plan.md` index + item files).

## Output

- Modified plan (items marked complete, updated with actual results)
- Code changes in the repository (committed or staged)

## Flow

```
Verified plan (Stage 3)
       │
       ▼
  ┌──────────────────────────┐
  │  Stage 4 (code)          │
  │  ┌────────────────────┐  │
  │  │  tick loop:        │  │
  │  │  pick next item    │  │
  │  │  spawn impl session│  │
  │  │  wait (on_complete)│  │
  │  │  mark item done    │  │
  │  │  check user inbox  │  │
  │  │  respond to user   │  │
  │  │  continue or stop  │  │
  │  └────────────────────┘  │
  │                          │
  │  ┌────────────────────┐  │
  │  │  Impl session      │──┤ spawned per item
  │  │  (item a3k)        │  │
  │  └────────┬───────────┘  │
  │  ┌────────┴───────────┐  │
  │  │  Impl session      │──┤ spawned next
  │  │  (item bf7)        │  │
  │  └────────┬───────────┘  │
  │           │              │
  │  User messages ──────────┤ can interrupt,
  │  Orchestrator responds ───┤ then resumes
  └──────────────────────────┘
             │
             ▼
    Modified plan + code changes
```

## Rules

### Sequential Execution

Items are executed **one at a time** in plan order. Each item must complete
before the next one starts. This preserves the dependency chain: item bf7
may depend on item a3k being done.

### Impl Sessions

Each item runs in an **implementation session** — a self-contained
`Internal` session (no user dialogue). Its terminal tool is
`implementation_complete` (fires `on_complete` when done).

The impl session receives:
- The item file (e.g., `a3k.md`) — what to change, where, expected result
- The current state of the repository (code on disk)
- A directive: "implement ONLY this item, nothing else"

The impl session works autonomously: reads code, makes changes, runs tests,
iterates. When done, it calls `implementation_complete` with success or
failure.

### Orchestrator Session

The orchestrator is a self-contained `Dialogue` session (it talks to the
user). Orchestration is driven by the **Stage 4 code** — the same
stage-code + `on_complete` pattern as Stage 0/1 — not by LLM tool calls:

1. The stage spawns an impl session for the next queued item.
2. The impl session's `on_complete` delivers a result message to the
   orchestrator via `send_message`.
3. The orchestrator session is `Idle` between items; it wakes on a
   `send_message` from an impl session or from the user.
4. The orchestrator updates `plan.md` (marks the item done) and the stage
   advances to the next item.

**Crucially:** if the user sends a message while an item is running, the
orchestrator responds AFTER the current item's session completes. It does
not interrupt running impl sessions — it waits, responds to the user, then
continues to the next item.

### User Interaction

While Stage 4 is running:
- User can send messages at any time — **natural language**, not commands
- Orchestrator checks for messages between items (not during — impl sessions run to completion)
- Orchestrator responds to user first, then resumes management

**What the user can change:** only items with status `⏳ queued`. Past is past — `✅ done` and `❌ failed` items are immutable. The `🔄 in progress` item is also untouchable while running. The user can delete, reorder, merge, split, or rewrite queued items.

Examples of what the user might say (not a fixed command set — the orchestrator LLM interprets intent):
- "Stop after this one" → halt after current item
- "I don't think we need xq2, remove it" → delete item from plan (only if `⏳ queued`)
- "bf7 failed, try again" → retry the item (status goes back to `⏳ queued`)
- "Merge a3k and bf7 into one" → combine items (only if both are `⏳ queued`)
- "What's left to do?" → status update
- User sends a question about the plan → orchestrator answers, continues

After responding, the orchestrator continues normally. The user communicates
with the orchestrator session, not with a command parser.

### Plan State

The `plan.md` index table is updated as items progress:

```markdown
## Items

| ID | Description | File | Status |
|----|-------------|------|--------|
| a3k | Update token validation in auth.rs | a3k.md | ✅ done |
| bf7 | Add refresh token logic | bf7.md | 🔄 in progress |
| xq2 | Update middleware for new tokens | xq2.md | ℹ️ need info |
| tst | Testing — verify changes | tst.md | ⏳ queued |
| rev | Review — check all changes | rev.md | ⏳ queued |
| fix | Fix — address review issues | fix.md | ⏳ queued |
```

Status values:

| Status | Meaning |
|--------|---------|
| `⏳ queued` | Not yet started |
| `🔄 in progress` | Currently executing |
| `✅ done` | Completed successfully |
| `❌ failed` | Execution failed |
| `ℹ️ need info` | Impl session has a question — needs user input before continuing |

When an impl session sets status to `need info`, the orchestrator:
1. Presents the item's question to the user — does NOT stop
2. Continues managing; user answers when ready
3. Passes the answer back to the impl session (or re-spawns it with the answer as context)
4. Updates status back to `in progress`

### Completion

The plan is complete when:
- All items are `✅ done`
- The testing, review, and fix steps are also done
- The orchestrator calls `advance_from_4_to_next_stage` → transition to Stage 5

### Error Handling

If an impl session fails:
- The item is marked as `❌ failed` in the index
- The orchestrator asks the user what to do — but does NOT stop
- The orchestrator continues managing: user can respond when ready
- The conversation continues naturally — the user can retry, delete, or
  otherwise rearrange the remaining items as they wish, in their own time

Aborting the **entire** plan (returning to an earlier stage) is not a Stage 4
action — it is handled by the system-level stage switch (see
[architecture.md](architecture.md)).

### Pausing / Resuming

> **Not implemented yet.** This section describes the intended design, not
> current behaviour. Today a restart does not restore sessions at all: nothing
> in production calls `SessionRegistry::load_from_disk`, and `init_plan_dir`
> rewrites `plan.md` on startup, resetting every status to `⏳ queued`. See
> [M5.0](../../process/m5.md#m50--saveload-make-a-restart-survivable).

Since the orchestrator is a self-contained session, pausing is trivial:
- The session is persisted to disk after every step
- If the gateway restarts, the session is loaded from disk
- A `send_message` spawns the runner; the runner continues from where it
  left off — same data, next step
- Items marked `✅ done` are not re-executed
- Items the user deleted are simply not in the plan anymore
- The `🔄 in progress` item is resumed — the impl session is loaded from
  disk and its runner continues. Crash recovery is free for all session types.
- Items with `ℹ️ need info` keep their question — the orchestrator re-presents them to the user

## Comparison with Current Orchestrator

| Aspect | Current (single session) | Stage 4 |
|--------|-------------------------|---------|
| Sessions | 1 impl session | N impl sessions (one per item) |
| Orchestration | Single session, single LLM call | Stage code + orchestrator session + impl sessions |
| Plan tracking | None | plan.md index with status column |
| User during execution | No interaction | Full interaction between items |
| Retry | Manual | Natural-language user interaction |
| Resume after restart | No | Planned — M5.0 (plan index tracks progress) |
