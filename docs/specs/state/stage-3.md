# Stage 3 — Final Plan Verification

Status: 📋 DESIGN (2026-07-20).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage3-flow.html](stage3-flow.html).

Prompts: [`prompts/stage-3-verify.md`](../../../crates/iskin_prompts/src/prompts/stage-3-verify.md).

## Purpose

Before writing code, before running tests, before compilation — verify each
plan item against the **actual codebase on disk**. Is this implementable or
is the plan nonsense?

- Stage 1: choose the approach
- Stage 2: detail the approach into atomic items
- Stage 3: **verify each item against actual code**

## Input

The plan directory from Stage 2 (`plan.md` index + item files).

## Output

Verification result per item:
```json
{
  "item_id": "a3k",
  "verdict": "ok" | "needs_changes" | "impossible",
  "split_suggested": false,
  "issues": ["The file uses JWT not session tokens — item description is wrong"],
  "suggested_fix": "Change item to: update JWT validation in auth.rs, not token validation"
}
```

## Flow

```
Plan directory (Stage 2)
       │
       ▼
  ┌─────────────────────────┐
  │  N parallel sessions     │  one per item
  │  Each reads actual code  │
  │  Checks feasibility      │
  └──────────┬──────────────┘
             │
             ▼
  ┌──────────────────────────┐
  │  User-LLM Dialogue       │
  │  fix / merge / split     │
  │  reorder / add / remove  │
  └──────────┬───────────────┘
             │
             ▼
  ┌─────────────────────────┐
  │  Final Presentation     │
  │  ✓ accept  ✏ modify    │
  └─────────────────────────┘
```

## Steps

### Step 1: Parallel Code Verification (N sessions)

One LLM session per plan item. All run in parallel.

Each session receives:
- Its specific item file (e.g., `a3k.md`)
- The actual code from referenced files (read from disk)
- Context: "the preceding items X, Y, Z have already been implemented"

Each session must answer:

| Question | Response |
|----------|----------|
| Is this item feasible given the actual code? | yes / no / partially |
| Should this item be split into multiple items? | yes, suggest split / no |
| Is the plan fundamentally impossible? | yes, explain why / no |
| What changes to the item are needed? | list of specific corrections |

**After all sessions complete:**
plan moves to user-LLM dialogue for review and any needed changes.

### Step 2: User-LLM Dialogue

The user enters a dialogue with an LLM. The LLM has
full context: the plan, all items, and the verification results.

**User can:**
- Ask LLM to merge items
- Ask LLM to split an item
- Ask LLM to rewrite item descriptions
- Ask LLM to reorder items
- Ask LLM to add/remove items

**LLM can:**
- Suggest merges where items overlap
- Suggest splits where an item is too complex
- Reject suggestions that contradict code reality

3-char IDs are stable — inserting/removing items doesn't renumber anything.

#### Aborting the Plan

Aborting the plan and returning to stage 0 is handled by the **system-level
stage switch** (see [`architecture.md`](architecture.md)), not by Stage 3.
Stage 3 itself has no abort/reject option.

### Step 3: Final Presentation

After user-LLM dialogue resolves all issues,
the final verified plan is presented to the user.

| User action | What happens |
|------------|-------------|
| **Accept as-is** | → Execution (impl sessions begin) |
| **Modify** | User edits the plan directly → re-verify → present again |

Aborting and returning to an earlier stage is handled by the system-level
stage switch, not by Stage 3.

The user has now seen the plan at three levels (strategy → detail → code-verified)
and makes the final call before implementation begins.
