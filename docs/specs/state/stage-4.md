# Stage 4 — Plan Execution

Status: 📋 DESIGN (2026-07-21).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage4-flow.html](stage4-flow.html).

Prompts: [`prompts/stage-4-orchestrator.md`](../../../crates/iskin_prompts/src/prompts/stage-4-orchestrator.md), [`prompts/stage-4-impl.md`](../../../crates/iskin_prompts/src/prompts/stage-4-impl.md).

## Purpose

Execute the verified plan item by item. The orchestrator session and each
impl session are both **sessions** (see [session-structure.md](../../concepts/session-structure.md#10-session--data--step-function)).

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
  │  Orchestrating Thread    │
  │                          │
  │  ┌────────────────────┐  │
  │  │  Main loop:        │  │
  │  │  pick next item    │  │
  │  │  spawn impl session│  │
  │  │  wait for result   │  │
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
  │           │              │
  │  ┌────────┴───────────┐  │
  │  │  Impl session      │──┤ spawned next
  │  │  (item bf7)        │  │
  │  └────────┬───────────┘  │
  │           │              │
  │  ┌────────┴───────────┐  │
  │  │  Impl session      │──┤ ...
  │  │  (item xq2)        │  │
  │  └────────────────────┘  │
  │                          │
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

Each item spawns an **implementation session** — same mechanism as all other
sessions (see [session-structure.md](../../concepts/session-structure.md)).

The impl session receives:
- The item file (e.g., `a3k.md`) — what to change, where, expected result
- The current state of the repository (code on disk)
- A directive: "implement ONLY this item, nothing else"

The impl session works autonomously: reads code, makes changes, runs tests,
iterates. When done, returns success or failure.

### Orchestrating Thread (also a session)

The orchestrator session is itself a **session** — data in the registry
(see [session-structure.md](../../concepts/session-structure.md)). Its tools:
`spawn_impl`, `send_message`, `sleep`. Each step it:
- Picks the next incomplete item from the plan index
- Spawns an impl session for it (tool call)
- Waits for the session to complete (sleeps — `run_one_step()` returns)
- Marks the item as done in `plan.md` (updates the index table)
- Checks for user messages before spawning the next item

Between steps, the orchestrator session is idle — just data (is_running = false). It wakes
when an impl session completes (message from impl → orchestrator) or when
the user sends a message.

**Crucially:** if the user sends a message while an item is running, the
orchestrator responds AFTER the current item's session completes. The orchestrator
does not interrupt running impl sessions — it waits, responds to the user,
then continues to the next item.

### User Interaction

While the orchestrator session is running:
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
with the orchestrator agent, not with a command parser.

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
- The orchestrator calls `advance_from_0_to_next_stage` → Transition to Stage 5

### Error Handling

If an impl session fails:
- The item is marked as `❌ failed` in the index
- The orchestrator asks the user what to do — but does NOT stop
- The orchestrator continues managing: user can respond when ready
- The conversation continues naturally — user decides (retry, delete, abort) in their own time

### Pausing / Resuming

Since the orchestrator is a session (data + `run_one_step()`), pausing is trivial:
- The orchestrator session is saved to disk (already persisted after every step)
- If the gateway restarts, the session is loaded from disk
- `run_one_step()` is called — same function, same data, next step
- Items marked `✅ done` are not re-executed
- Items the user deleted are simply not in the plan anymore
- The `🔄 in progress` item is resumed — the impl session is loaded from
  disk and `run_one_step()` continues from where it left off. Crash recovery
  is free for all session types.
- Items with `ℹ️ need info` keep their question — the orchestrator re-presents them to the user

## Comparison with Current Orchestrator

| Aspect | Current (single session) | Stage 4 |
|--------|-------------------------|---------|
| Sessions | 1 impl session | N impl sessions (one per item) |
| Orchestration | Orchestrator::run_main_session | Orchestrator session + impl sessions (all `run_one_step()`) |
| Plan tracking | None | plan.md index with status column |
| User during execution | No interaction | Full interaction between items |
| Retry | Manual | Natural-language user interaction |
| Resume after restart | No | Yes — plan index tracks progress |
