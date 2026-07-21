# Stage 4 — Plan Execution

Status: 📋 DESIGN (2026-07-21).
Part of: [Planning Architecture](planning-architecture.md).

## Purpose

Execute the verified plan item by item. Each item gets its own implementation
session. A main manager thread orchestrates all items, responds to user
messages, and tracks plan progress.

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
  │  Manager Thread          │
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
  │  Manager responds ───────┤ then resumes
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

Each item spawns an **implementation session** — the same mechanism already
used by the orchestrator for `SessionKind::Implementation`. The session
receives:
- The item file (e.g., `a3k.md`) — what to change, where, expected result
- The current state of the repository (code on disk)
- A directive: "implement ONLY this item, nothing else"

The impl session works autonomously: reads code, makes changes, runs tests,
iterates. When done, returns success or failure.

### Manager Thread

The manager thread:
- Picks the next incomplete item from the plan index
- Spawns an impl session for it
- Waits for the session to complete
- Marks the item as done in `plan.md` (updates the index table)
- Checks for user messages **before** spawning the next item
- Can sleep — the manager is idle when all items are done or when waiting
  for a running item to complete

**Crucially:** if the user sends a message while an item is running, the
manager responds AFTER the current item's session completes. The manager
does not interrupt running impl sessions — it waits, responds to the user,
then continues to the next item.

### User Interaction

While the manager is running:
- User can send messages at any time — **natural language**, not commands
- Manager checks for messages between items (not during — impl sessions run to completion)
- Manager responds to user first, then resumes management

Examples of what the user might say (not a fixed command set — the manager LLM interprets intent):
- "Stop after this one" → halt after current item
- "I don't think we need xq2, remove it" → delete item from plan
- "bf7 failed, try again" → retry the item
- "What's left to do?" → status update
- User sends a question about the plan → manager answers, continues

After responding, the manager continues normally. The user communicates
with the manager agent, not with a command parser.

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

When an impl session sets status to `need info`, the manager:
1. Presents the item's question to the user
2. Waits for the user's answer
3. Passes the answer back to the impl session (or re-spawns it with the answer as context)
4. Updates status back to `in progress`

### Completion

The plan is complete when:
- All items are `✅ done`
- The testing, review, and fix steps are also done
- The manager marks the plan as complete and exits

### Error Handling

If an impl session fails:
- The item is marked as `❌ failed` in the index
- The manager pauses and presents the failure to the user
- User decides how to proceed (retry, delete, abort) — in natural language

### Pausing / Resuming

The manager can be suspended and resumed:
- If the gateway restarts, the manager resumes from the plan index
- Items marked `✅ done` are not re-executed
- Items the user deleted are simply not in the plan anymore
- The `🔄 in progress` item is treated as `❌ failed` on resume (the session can't be recovered)
- Items with `ℹ️ need info` keep their question — the manager re-presents them to the user

## Comparison with Current Orchestrator

| Aspect | Current (single session) | Stage 4 |
|--------|-------------------------|---------|
| Sessions | 1 impl session | N impl sessions (one per item) |
| Manager | Orchestrator::run_main_session | Separate manager thread |
| Plan tracking | None | plan.md index with status column |
| User during execution | No interaction | Full interaction between items |
| Retry | Manual | Natural-language user interaction |
| Resume after restart | No | Yes — plan index tracks progress |
