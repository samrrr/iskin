# Stage 3 — Final Plan Verification

Status: 📋 DESIGN (2026-07-20).
Part of: [Planning Architecture](planning-architecture.md).
Diagram: [stage3-flow.html](../diagrams/stage3-flow.html).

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
  │  N parallel streams     │  one per item
  │  Each reads actual code  │
  │  Checks feasibility      │
  └──────────┬──────────────┘
             │
      ┌──────┴──────┐
      ▼              ▼
   all ok        problems found
      │              │
      │              ▼
      │    ┌──────────────────┐
      │    │  User-LLM Dialog │
      │    │  fix / merge /   │
      │    │  split items     │
      │    │                  │
      │    │  abort word:     │
      │    │  ai_zz_plan_     │
      │    │  back_to_conv    │
      │    └────────┬─────────┘
      │             │
      └──────┬──────┘
             ▼
  ┌─────────────────────────┐
  │  Final Presentation     │
  │  ✓ accept  ✏ modify    │
  │  ✗ full abort           │
  └─────────────────────────┘
```

## Steps

### Step 1: Parallel Code Verification (N streams)

One LLM stream per plan item. All run in parallel.

Each stream receives:
- Its specific item file (e.g., `a3k.md`)
- The actual code from referenced files (read from disk)
- Context: "the preceding items X, Y, Z have already been implemented"

Each stream must answer:

| Question | Response |
|----------|----------|
| Is this item feasible given the actual code? | yes / no / partially |
| Should this item be split into multiple items? | yes, suggest split / no |
| Is the plan fundamentally impossible? | yes, explain why / no |
| What changes to the item are needed? | list of specific corrections |

**After all streams complete:**
- All `ok` → plan is verified, go to final presentation
- Any `needs_changes` or `impossible` → enter user-LLM dialogue

### Step 2: User-LLM Dialogue (if problems found)

If any item is flagged, user enters a dialogue with an LLM. The LLM has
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

#### Special Abort Word

The user can abort the entire plan at any point by sending a message
consisting of **exactly and only** the special word:

```
ai_zz_plan_back_to_conversation
```

**Designed to never be typed accidentally:**
- Long enough to be unambiguous
- Contains underscores and uncommon letter combinations
- Only recognized when it's the **entire message** (no other text)

When received: plan is discarded, user returns to Conversation to
reformulate their intent from scratch.

### Step 3: Final Presentation

After verification passes (all `ok`) or user-LLM dialogue resolves all issues,
the final verified plan is presented to the user.

| User action | What happens |
|------------|-------------|
| **Accept as-is** | → Execution (impl sessions begin) |
| **Modify** | User edits the plan directly → re-verify → present again |
| **Full abort** | Plan discarded → return to Conversation |

The user has now seen the plan at three levels (strategy → detail → code-verified)
and makes the final call before implementation begins.
