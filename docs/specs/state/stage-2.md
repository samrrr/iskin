# Stage 2 — Code-Level Refinement

Status: 📋 DESIGN (2026-07-20).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage2-flow.html](stage2-flow.html).
Design: [`stage-2-design.md`](stage-2-design.md) — resolved decisions + implementation design.

Prompts: [`prompts/stage-2-architect.md`](../../../crates/iskin_prompts/src/prompts/stage-2-architect.md), [`prompts/stage-2-concretize.md`](../../../crates/iskin_prompts/src/prompts/stage-2-concretize.md), [`prompts/stage-2-review.md`](../../../crates/iskin_prompts/src/prompts/stage-2-review.md), [`prompts/stage-2-fix.md`](../../../crates/iskin_prompts/src/prompts/stage-2-fix.md).

## Purpose

Take a selected strategy from Stage 1 and expand it into atomic sub-items
with per-item detail files. Add mandatory testing, review, and fix steps.
Concretize the review instructions. Review and let the user revise.

## Input

A single plan from Stage 1 (user-selected, user-modified, or user-written).

## Output Structure

The plan is a **directory of files** — an index (`plan.md`) + one file
per item, each identified by a 3-random-character code:

```
plan/
├── plan.md          ← overview + INDEX of all items
├── a3k.md           ← item a3k: update token validation
├── bf7.md           ← item bf7: add refresh logic
└── xq2.md           ← item xq2: update middleware
```

**plan.md structure:**
```markdown
# [Title]

## Items

| ID | Description | File |
|----|-------------|------|
| a3k | Update token validation in auth.rs | a3k.md |
| bf7 | Add refresh token logic | bf7.md |
| xq2 | Update middleware for new tokens | xq2.md |
```

**Each item file** (`a3k.md`, etc.): title + description of the change,
which files, expected result. Words only, no code blocks.

**Structure validation:**
- `plan.md` must have an `## Items` section with a table
- Every row in the table must have a corresponding `.md` file
- Every item file must appear as a row in the table
- All IDs must be exactly 3 characters
- IDs are **LLM-generated** and **system-validated**; `tst`/`rev`/`fix` are reserved
- Malformed → error with a specific message naming the problem → fix and retry

## Flow

```
Selected plan (Stage 1)
       │
       ▼
  ┌─────────────────────┐
  │  Expand to items    │  1 session: split into atomic sub-items
  │  + per-item files   │  words only, no code blocks
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  System appends     │  + testing step
  │  3 mandatory steps  │  + review step
  │                     │  + fix step
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  Concretize         │  1 session: fill testing+review steps
  │                     │  with specifics
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  Review loop        │  up to 5 rounds
  │  review → fix → …   │
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  USER REVIEWS       │
  │  ✓ accept           │
  │  ✏ revise           │
  │  ✗ reject+restart   │
  │  ✎ write own        │
  └─────────────────────┘
```

## Steps

### Step 1: Expand the Plan

One LLM session (with read/write tools). Splits the Stage 1 plan into atomic sub-items.

- Each sub-item must be ONE relatively simple operation
- Describe what changes, approximate files, expected result
- Words only — no code blocks
- Do NOT add testing/review/fix steps (system adds them automatically)
- You MAY add extra testing/review/fix steps if the task genuinely needs them

**Atomic item rule:** "Rewrite the entire auth module" is NOT valid — it
must be broken into "extract token validation", "add refresh logic",
"update middleware", etc. An item may touch multiple files only if those
files are all part of one coherent change.

### Step 2: System Appends 3 Mandatory Steps

After the architect produces the plan, the system automatically appends
three final items:

| Step | Purpose |
|------|---------|
| **Testing** | Verify the changes work correctly |
| **Review** | Code review of all changed files |
| **Fix** | Address issues found during review |

The architect does NOT need to include these — the system guarantees they
exist. The architect CAN add extra testing/review steps for intermediate
checks (e.g., "after item a3k, run integration tests before continuing").

### Step 3: Concretize Testing & Review Steps

One LLM session (with read/write tools). Analyzes the expanded plan and fills in the testing and review
steps with **concrete specifics**:

- **Testing:** what exactly to test, which framework, expected outcomes
- **Review:** specific files to focus on, edge cases, what could silently break

This is NOT a review itself — it's preparing the review instructions.

### Step 4: Review Loop (up to 5 rounds)

Same adversarial pattern as Stage 1, but **5 rounds** (more detail →
more surface area for errors).

```
Plan → Review #1 → fix → Review #2 → fix → … → Review #5
```

Each round = fresh LLM session. Fixer sees plan + issues.
Reviewer sees current plan only. The reviewer writes the verdict +
issues to `plan.review.json` and calls `review_complete` (terminal);
the system reads the file and drives the loop.

| Round 5 verdict | Result |
|-----------------|--------|
| `ok` | Plan is clean |
| `fixable` | Plan survives with errors attached |
| `destroy` | Plan eliminated |

### Step 5: User Review

User sees the expanded plan with all items, testing instructions,
and review instructions.

| User action | What happens |
|------------|-------------|
| **Accept** | → Stage 3 |
| **Revise** | User acts as reviewer — requests specific fixes. Unlimited rounds. |
| **Reject & restart** | Discarded → back to Stage 0, reformulate intent |
| **Write own plan** | User edits `plan/` files directly (out-of-band); system validates the directory → Stage 3 |

**Key difference from Stage 1:** the user is a reviewer, not just a picker.
They say "change item bf7 to also handle edge case X" and the system
regenerates. This loop continues until the user is satisfied.
