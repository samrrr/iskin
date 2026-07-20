# Planning — Multi-Stage Iterative Architecture

Status: 📋 DESIGN (2026-07-20).
Replaces: single-pass Planner (`iskin_core::planner`, M2.4b).

## Motivation

Current planner makes one LLM call and produces a flat linear plan. This is fragile:
- One model, one attempt, one result — no exploration of alternatives
- No comparison between approaches
- No review/validation of plan quality
- No user visibility into trade-offs

The new model treats planning as a multi-stage process with parallel exploration,
merging, review, and refinement. Each stage narrows the solution space while
increasing detail. **The user always has the final say.**

---

## LLM Output Validation Rule

**Every LLM output must match the expected structure exactly.** If the LLM
produces malformed output (wrong JSON schema, missing required fields,
invalid file format), the system rejects it with a specific error and the
LLM must retry.

The LLM gets **20 attempts** to produce valid output. After 20 failures:
- The LLM is clearly broken
- Don't burn tokens further
- Emit a fatal error and stop the program

This applies to ALL stages — every LLM call that produces structured output.

---

## Stage 0 — Initial Plan Formation (Dialogue)

**Purpose:** Before strategy exploration, the user forms a baseline plan
in free form. This is a dialogue — not a fixed pipeline.

### Flow

```
User: "I want to fix the build error in iskin-core"
  ↓
LLM: "Which build error? Can you show me the error message?"
  ↓
User: "src/types.rs line 42: expected Foo, found Bar"
  ↓
LLM: "Got it. The error is in types.rs. Should I focus on just fixing
      this one file, or are there related changes elsewhere?"
  ↓
User: "Also check if any imports need updating"
  ↓
LLM: "Updated plan: fix type mismatch in types.rs + audit imports.
      Anything else?"
  ↓
User: "Следующая стадия"
  ↓
→ Stage 1 with the formed baseline plan
```

### Rules

- The LLM asks clarifying questions at each step
- The LLM records and adjusts the plan per user's wishes
- The conversation continues until the user types **"Следующая стадия"**
  (exact phrase) as their entire message
- The output is a **free-form plan file** — no structure requirements,
  just a markdown document capturing what the user wants
- This plan becomes the input to Stage 1

**Output:** a single `plan.md` file in free form. Example:

```markdown
# Fix build error in iskin-core

## Problem
src/types.rs line 42: `expected Foo, found Bar`
Cause: Foo was renamed to Baz in commit abc123

## What needs to happen
1. Fix the type reference in types.rs (Foo → Baz)
2. Audit all imports that reference Foo
3. Verify the build passes after changes

## Constraints
- Only touch iskin-core crate
- No API-breaking changes
```

---

## Stage 1 — Strategy Generation

### Input

The free-form `plan.md` from Stage 0.

### Output Format

Each strategy is a **simple markdown document** with a strict structure:

```markdown
# [Title]

## Plan

1. First numbered item — what to do
2. Second numbered item — what to do
3. ...

## Pros

- Why this approach is good
- What improves
- What risks are avoided

## Cons

- What could go wrong
- What might break
- What is not addressed
```

**Structure validation:**
- MUST have a `# Title` heading
- MUST have a `## Plan` section with numbered items
- MUST have a `## Pros` section (non-empty — at minimum "none identified")
- MUST have a `## Cons` section (non-empty — at minimum "none identified")
- Missing any section → malformed → error → retry (up to 20 attempts)

### High-Level Flow

```
Stage 0 plan (free form)
       │
       ▼
  ┌─────────────────────┐
  │  Stage 1: Strategy  │
  │                     │
  │  3 parallel streams │
  │  ┌─────┐ ┌─────┐ ┌──┴──┐
  │  │ Min │ │ Bal │ │Deep │
  │  └──┬──┘ └──┬──┘ └──┬──┘
  │     └───────┼───────┘
  │             ▼
  │       Merge #1 (dedup)
  │             │
  │     N parallel reviews
  │     (3-round fix loop)
  │             │
  │       Merge #2 (rank)
  │             │
  │       User decides ✓✏✗
  └─────────────────────┘
```

See `docs/diagrams/stage1-flow.html` for the detailed diagram.

### Step 1: Parallel Strategy Generation (3 streams)

All three share the same **system prompt** describing the planning task.
They differ only in the **goal directive** appended to the user's request.

| Stream | Directive | Output |
|--------|-----------|--------|
| **Minimal Fix** | "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects." | 1-3 strategies |
| **Balanced** | "Find 1-3 **reasonable solutions** that balance effort and quality. Pragmatic, well-scoped." | 1-3 strategies |
| **Deep Fix** | "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements." | 1-3 strategies |

Each strategy = one markdown file with `# Title`, `## Plan`, `## Pros`, `## Cons`.

Rules:
- Minimum 1 strategy, maximum 3 per stream
- If a stream cannot find a viable strategy, it returns an empty list (valid)
- Structure validation applies (up to 20 retries per output)

### Step 2: Merge #1 — Deduplication Only

One LLM call. Receives all strategies from all 3 streams. Does exactly ONE
thing: remove duplicates.

Multiple streams may independently arrive at the same fundamental idea.
The merge identifies near-duplicates and keeps the best-worded version.

**NO ranking at this stage.** Plans have not been reviewed yet.

### Step 3: Parallel Review + Fix Loop

N parallel review threads — one per deduplicated plan.

Each reviewer receives **only the plan**. One job: catch LLM nonsense.

| Verdict | Meaning |
|---------|---------|
| `ok` | Plan is coherent |
| `fixable` | Plan has errors but salvageable |
| `destroy` | Fundamentally impossible — eliminate |

Fix loop: exactly 3 rounds (review → fix → review → fix → review).
Each round = fresh LLM call from scratch.

**After Round 3:** `ok` → clean. `fixable` → survives with errors attached.
`destroy` → eliminated.

### Step 4: Merge #2 — Ranking

One LLM call. Takes all surviving plans and ranks them by quality.
Flagged plans (fixable after 3 rounds) rank lower.

### Step 5: User Decision

| User action | What happens |
|------------|-------------|
| **Accept plan** | Plan goes to Stage 2 |
| **Modify plan** | Plan goes to Stage 2 with user's comment |
| **Reject all** | All discarded → back to Conversation, reformulate intent |

**Zero plans survive:** user writes their own preliminary plan → directly to Stage 2.

---

## Stage 2 — Code-Level Refinement

### Input

A single plan from Stage 1 (user-selected, user-modified, or user-written).

### Output Structure

The plan is now a **directory of files** — an index (`plan.md`) + one file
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

**Structure validation applies** — plan.md must have the Items table,
each item file must exist for every row in the table, all IDs must be
exactly 3 characters. Malformed → error → retry (up to 20).

### High-Level Flow

```
Selected plan (Stage 1)
       │
       ▼
  ┌─────────────────────┐
  │  Expand to items    │  1 LLM: split into atomic sub-items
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
  │  Concretize         │  1 LLM: fill testing+review steps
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

See `docs/diagrams/stage2-flow.html` for the detailed diagram.

### Step 1: Expand the Plan

One LLM stream. Splits the Stage 1 plan into atomic sub-items.

- Each sub-item must be ONE relatively simple operation
- Describe what changes, approximate files, expected result
- Words only — no code blocks
- Do NOT add testing/review/fix steps (system adds them)
- You MAY add extras if genuinely needed

### Step 2: System Appends 3 Mandatory Steps

After the architect produces the plan, the system automatically appends
three final items: Testing, Review, Fix.

### Step 3: Concretize Testing & Review Steps

One LLM. Fills the testing and review steps with concrete specifics:
what to test, what to watch for, edge cases.

### Step 4: Review Loop (up to 5 rounds)

Same adversarial pattern as Stage 1, but 5 rounds.

### Step 5: User Review

| User action | What happens |
|------------|-------------|
| **Accept** | → Stage 3 |
| **Revise** | User = reviewer, unlimited fix rounds |
| **Reject & restart** | Back to Conversation |
| **Write own plan** | User provides plan/ directory → Stage 3 |

---

## Stage 3 — Final Plan Verification

### Input

The plan directory from Stage 2 (plan.md index + item files).

### Purpose

Before writing code, before compilation — verify each item against the
**actual codebase on disk**. Is this implementable or nonsense?

### High-Level Flow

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

See `docs/diagrams/stage3-flow.html` for the detailed diagram.

### Step 1: Parallel Code Verification (N streams)

One LLM stream per plan item. All parallel.

Each stream receives:
- Its specific item file
- The actual code from referenced files (read from disk)
- Context: "preceding items X, Y, Z have already been implemented"

Output: `ok` | `needs_changes` | `impossible`.

**All `ok`** → verified, go to final presentation.
**Any problem** → user-LLM dialogue.

### Step 2: User-LLM Dialogue

User and LLM discuss and fix plan issues — merge items, split items,
rewrite descriptions. 3-char IDs are stable.

**Special abort word** (`ai_zz_plan_back_to_conversation`) — typed as the
entire message → plan discarded → back to Conversation.

### Step 3: Final Presentation

| User action | What happens |
|------------|-------------|
| **Accept as-is** | → Execution (impl sessions) |
| **Modify** | Edit → re-verify → present again |
| **Full abort** | → Conversation |

---

## Complete Pipeline

```
Stage 0: user-LLM dialogue → free-form plan.md
       │  (user says "Следующая стадия")
       ▼
Stage 1: 3 streams → dedup → 3r review → rank → user picks
       │
       ▼
Stage 2: expand → +test/review/fix → concretize → 5r review → user reviews
       │
       ▼
Stage 3: N-stream code verify → user-LLM dialogue → final presentation
       │
       ▼
Execution (impl sessions)
```

## Review Loop Summary

| Stage | Reviews | Rounds | Parallelism |
|-------|---------|--------|-------------|
| 0 | None | N/A | N/A (dialogue) |
| 1 | N streams (per plan) | 3 | Parallel reviews |
| 2 | 1 stream | 5 | Sequential fix |
| 3 | N streams (per item) | User-guided | Parallel verification |

## Output Validation per Stage

| Stage | Output | Validated? | Max retries |
|-------|--------|-----------|-------------|
| 0 | Free-form plan.md | No — user writes it | 0 |
| 1 | Strategy .md with #Title, ##Plan, ##Pros, ##Cons | Yes — must match structure | 20 |
| 2 | plan.md index + item-XXX.md files | Yes — index table + file count match | 20 |
| 3 | Verification JSON per item | Yes — valid verdict enum | 20 |

## Implementation Notes

### Stream orchestration

```
Main
├── Stage 1
│   ├── strategy_stream_minimal  ─┐
│   ├── strategy_stream_balanced ─┤ parallel
│   ├── strategy_stream_deep     ─┘
│   ├── merge_stream             (dedup only, after all 3)
│   ├── review_thread_N          (N parallel)
│   │   └── fix_rounds           (sequential per plan, max 3)
│   ├── merge_ranking_stream     (rank survivors)
│   └── present to user → user decides
├── Stage 2 (after user accepts/modifies a plan)
│   └── ...
└── Stage 3 (after Stage 2 completes)
    └── ...
```

### Plan count

| Stage | Min | Max |
|-------|-----|-----|
| After generation (3 streams × 1-3) | 3 | 9 |
| After dedup | 0 | 7 |
| After review + destroy | 0 | 7 |
| After ranking | 0 | 7 |
| Presented to user | 0 | 7 |

### Session kinds

New `SessionKind` variants may be needed:
- `PlanningStrategy` — generates a strategy (per directive)
- `PlanningMerge` — deduplicates or ranks
- `PlanningReview` — checks coherence
- `PlanningFix` — fixes a plan based on review feedback

Or reuse `SessionKind::Implementation` with different system prompts.

### Comparison with current planner

| Aspect | Current (M2.4b) | New |
|--------|-----------------|-----|
| Stages | 0 (user→planner→exec) | 4 (0–3) |
| LLM calls | 1 | 3+1+N+(N×6)+1 |
| Exploration | None | 3-9 strategies |
| Review | None | Adversarial per plan |
| User role | None | Decides at every stage |
| Validation | None | Structure enforced, 20 retries |
| Plan format | Flat step list | .md files per stage |
