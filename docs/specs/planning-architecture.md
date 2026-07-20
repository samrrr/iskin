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

## Overview: Three Stages

```
Stage 1: Strategy → 3 streams × 1-3 plans → dedup → review+fix → rank → user picks
Stage 2: Code-level → expand to sub-items → append test/review/fix → concretize → review+fix → user reviews
Stage 3: Final → N-stream code verify → user-LLM dialogue → final presentation → execution
```

---

## Stage 1 — Strategy Generation

### High-Level Flow

```
                         ┌─────────────────────┐
                         │  User wants: "..."   │
                         └─────────┬───────────┘
                                   │
              ┌────────────────────┼────────────────────┐
              ▼                    ▼                    ▼
    ┌─────────────────┐ ┌─────────────────┐ ┌─────────────────┐
    │  Minimal Fix    │ │   Balanced      │ │   Deep Fix      │
    │  (1-3 plans)    │ │   (1-3 plans)   │ │   (1-3 plans)   │
    └────────┬────────┘ └────────┬────────┘ └────────┬────────┘
             │                   │                   │
             └───────────────────┼───────────────────┘
                                 │  up to 9 plans
                                 ▼
                      ┌─────────────────────┐
                      │   Merge #1          │
                      │   (dedup only)      │
                      │   no ranking yet    │
                      └──────────┬──────────┘
                                 │  deduplicated list (N plans)
                                 │
              ┌──────────────────┼──────────────────┐
              ▼                  ▼                  ▼
    ┌─────────────────┐ ┌──────────────┐ ┌─────────────────┐
    │  Review plan 1  │ │ Review ...   │ │  Review plan N  │
    │  → fix → review │ │ → fix → rev  │ │  → fix → review │
    │  (up to 3 rnds) │ │ (up to 3)    │ │  (up to 3 rnds) │
    └────────┬────────┘ └──────┬───────┘ └────────┬────────┘
             │                 │                   │
             └─────────────────┼───────────────────┘
                               │  surviving plans
                               ▼
                    ┌─────────────────────┐
                    │   Merge #2          │
                    │   (rank + present)  │
                    └──────────┬──────────┘
                               │  ranked list
                               ▼
                    ┌─────────────────────┐
                    │   USER DECIDES      │
                    │  ✓ accept one       │
                    │  ✏ modify one       │
                    │  ✗ reject all       │
                    └─────────────────────┘
```

### Trigger

Conversation confirms user intent → sends `create_plan` command to Main.

Main receives:
```
User wants: {concrete goal}
Context: {relevant facts, constraints, entities}
```

### Step 1: Parallel Strategy Generation (3 streams)

All three share the same **system prompt** describing the planning task.
They differ only in the **goal directive** appended to the user's request.

| Stream | Directive | Output |
|--------|-----------|--------|
| **Minimal Fix** | "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects." | 1-3 strategies |
| **Balanced** | "Find 1-3 **reasonable solutions** that balance effort and quality. Pragmatic, well-scoped." | 1-3 strategies |
| **Deep Fix** | "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements." | 1-3 strategies |

**Output format** (each stream produces JSON):
```json
{
  "strategies": [
    {
      "id": "strategy-uuid",
      "title": "Short descriptive title",
      "summary": "2-3 sentence summary",
      "approach": "1-2 pages of markdown describing the approach. No code — only the shape of the solution, what would change, and why.",
      "pros": ["Why this is good", "What improves", "What risks are avoided"],
      "cons": ["What could go wrong", "What might break", "What is not addressed"]
    }
  ]
}
```

Rules:
- Minimum 1 strategy, maximum 3 per stream
- If a stream cannot find a viable strategy, it returns an empty list (valid)
- `pros` and `cons` are **mandatory** — if none exist, mark as `"none identified"` (NOT an empty array)
- Plan is ~1-2 pages of markdown text — high-level, no code

### Step 2: Merge #1 — Deduplication Only

A **dedicated merge stream** (1 LLM call, non-parallel) receives all strategies
from all 3 streams and does exactly ONE thing: remove duplicates.

Multiple streams may independently arrive at the same fundamental idea with
different wording. The merge identifies near-duplicates and keeps the
best-worded version.

**Crucially: NO ranking at this stage.** Plans have not been reviewed yet —
ranking unreviewed plans is meaningless.

Output:
```json
{
  "strategies": [
    { "id": "s1", "title": "...", "approach": "...", "pros": [...], "cons": [...] },
    { "id": "s3", "title": "...", "approach": "...", "pros": [...], "cons": [...] }
  ],
  "removed_duplicates": 2,
  "duplicates_note": "s1 and s2 were identical approaches — kept s1 (better wording)"
}
```

### Step 3: Parallel Review + Fix Loop

**Purpose:** Catch LLM-generated nonsense. Review has ONE job — check whether
the plan is coherent, properly written, and possible in principle.

**Process:**

Each deduplicated plan gets its own review thread. All run in parallel.

Each reviewer receives **only the plan** (no user request, no codebase context).
The reviewer is told: "Here is a plan. Check it for coherence."

Review output:
```json
{
  "strategy_id": "s1",
  "verdict": "ok" | "fixable" | "destroy",
  "issues": ["Specific problem 1", "Specific problem 2"],
  "summary": "One-sentence assessment"
}
```

| Verdict | Meaning | What happens |
|---------|---------|-------------|
| `ok` | Plan is coherent — no nonsense | Plan is ready |
| `fixable` | Plan has errors but salvageable | Enter fix loop (see below) |
| `destroy` | Fundamentally impossible | Eliminated permanently |

#### Fix loop: exactly 3 rounds

```
Plan → Review #1 → fix → Review #2 → fix → Review #3
```

Each round is a **fresh LLM call from scratch**. The fixer sees only the plan
and the reviewer's issues. The reviewer sees only the current plan (not
previous reviews).

**After Round 3:**

| Round 3 verdict | Result |
|-----------------|--------|
| `ok` | Plan is clean and ready |
| `fixable` | Plan survives but is **flagged with errors attached**. The last reviewer's issues are shown to the user alongside the plan. |
| `destroy` | Plan eliminated |

We tried 3 times. If errors remain, we're honest — the user sees the plan
with a note: "The reviewer found these remaining issues: …" The user
decides whether to accept anyway, modify, or reject.

### Step 4: Merge #2 — Ranking

Now we have a list of surviving plans — those that passed review (`ok`) or
survived with flags (`fixable` after 3 rounds).

A **second merge stream** (1 LLM call) takes all surviving plans and ranks them
by quality:

- How well does the plan address the user's goal?
- How clear and actionable is the approach?
- Are pros/cons well-reasoned?
- Does the plan have reviewer flags? (flagged plans rank lower)

Output:
```json
{
  "ranked_plans": [
    {
      "rank": 1,
      "strategy_id": "s3",
      "title": "...",
      "summary": "...",
      "pros": [...],
      "cons": [...],
      "review_status": "ok",
      "review_notes": null
    },
    {
      "rank": 2,
      "strategy_id": "s1",
      "title": "...",
      "summary": "...",
      "pros": [...],
      "cons": [...],
      "review_status": "fixable",
      "review_notes": ["The reviewer found: cons miss edge case X"]
    }
  ]
}
```

### Step 5: User Decision

The ranked list is presented to the user. The user has **three options** for
each plan, plus one global option:

| User action | What happens |
|------------|-------------|
| **Accept plan** | Plan goes to Stage 2 (code-level refinement) |
| **Modify plan** | Plan goes to Stage 2 with the user's comment attached: "Do this but also consider Y, and don't touch Z" |
| **Reject all** | All plans discarded. Conversation restarts — user clarifies what they actually want. System goes back to intent discussion. |

**Edge case: zero plans survive.** If all plans are destroyed by review or
no stream produced a viable strategy, the user still has a path forward:
write their own preliminary plan. The user provides a free-text description
of how they want the problem solved, and this user-written plan goes directly
to Stage 2. The system doesn't second-guess — if the user says this is the
approach, it's the approach.

The user owns the final decision. The system proposes — the user disposes.

If the user accepts or modifies a plan, that single selected plan proceeds
to Stage 2.

If zero plans survive (all destroyed by review or no stream produced anything),
the user writes their own preliminary plan as free text and it goes directly
to Stage 2.

---

## Stage 2 — Code-Level Refinement

### Input

A single plan from Stage 1 — either user-selected from the ranked list,
user-modified with a comment, or user-written from scratch (zero-plans fallback).

### High-Level Flow

```
Selected plan (Stage 1)
       │
       ▼
  ┌─────────────────────┐
  │  Expand plan        │  1 LLM: split into atomic sub-items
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
  │  Analyze plan       │  1 LLM: fill testing+review steps
  │  (concretize)       │  with specifics
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  Review loop        │  up to 5 rounds
  │  review → fix → …   │  adversarial, fresh LLM each round
  └──────────┬──────────┘
             │
             ▼
  ┌─────────────────────┐
  │  USER REVIEWS       │
  │  ✓ accept           │
  │  ✏ revise           │
  │  ✗ reject + restart │
  │  ✎ write own        │
  └─────────────────────┘
```

### Step 1: Expand the Plan

One LLM stream receives the Stage 1 plan and expands it into detailed sub-items.

**Instructions to the LLM:**
- Split the high-level approach into atomic, concrete sub-items
- Each sub-item must be ONE relatively simple operation
- Describe what changes, in approximately which files, and what the
expected result is
- Still **words only** — no code blocks, no exact diff hunks
- Many small items are better than a few huge ones
- Do NOT add testing/review/fix steps — they are added automatically
- You MAY add extra testing/review/fix steps if the task genuinely needs them

**Output structure:**

One main plan file + one detail file per item. The main `plan.md` includes
an index of all items with their 3-char IDs:

```
plan/
├── plan.md          ← overview + INDEX of all items
├── a3k.md           ← item a3k: update token validation
├── bf7.md           ← item bf7: add refresh logic
└── xq2.md           ← item xq2: update middleware
```

**plan.md index section:**
```markdown
## Items

| ID | Description | File |
|----|-------------|------|
| a3k | Update token validation in auth.rs | a3k.md |
| bf7 | Add refresh token logic | bf7.md |
| xq2 | Update middleware for new tokens | xq2.md |
```

**Atomic item rule:** each sub-item must be a single, relatively simple
operation. "Rewrite the entire auth module" is NOT valid — that would be
broken into "extract token validation", "add refresh logic", "update
middleware", etc. An item may touch multiple files only if those files
are all part of one coherent change.

### Step 2: System Appends 3 Mandatory Steps

After the architect produces the plan, the system automatically appends
three final items to the item list:

| Step | Purpose |
|------|---------|
| **Testing** | Verify the changes work correctly |
| **Review** | Code review of all changed files |
| **Fix** | Address issues found during review |

The architect does NOT need to include these — the system guarantees they
exist. The architect CAN add extra testing/review steps if the task needs
intermediate checks (e.g., "after item-003, run integration tests before
continuing").

### Step 3: Concretize Testing & Review Steps

A separate LLM stream (1 call) analyzes the expanded plan and fills in
the testing and review steps with **concrete specifics**:

For the testing step, it writes:
- What exactly should be tested?
- Which test framework or approach?
- What expected outcomes verify correctness?

For the review step, it writes:
- What specific files/changes to focus on?
- What patterns or edge cases to watch for?
- What could silently break?

This is NOT a review itself — it's **preparing the review instructions**
that the implementation stage will follow.

### Step 4: Review Loop (up to 5 rounds)

Same adversarial pattern as Stage 1, but up to 5 rounds (more detail →
more room for errors to catch).

```
Plan → Review #1 → fix → Review #2 → fix → … → Review #5
```

Each round: fresh LLM call from scratch. Reviewer sees only the current
plan. Fixer sees only the plan + reviewer's issues.

| Round 5 verdict | Result |
|-----------------|--------|
| `ok` | Plan is clean — goes to user review |
| `fixable` | Plan survives with errors attached |
| `destroy` | Plan eliminated |

### Step 5: User Review

User sees the expanded plan with all sub-items, testing instructions,
and review instructions.

| User action | What happens |
|------------|-------------|
| **Accept** | Plan goes to Stage 3 (final) |
| **Revise** | User acts as reviewer — requests specific fixes. System regenerates the plan with user's feedback. User can revise as many times as they want. |
| **Reject & restart** | Plan discarded. Return to Conversation — user reformulates what they want. Planning pipeline restarts from intent clarification. |
| **Write own plan** | User provides their own `plan.md` + `item-NNN.md` files. Goes directly to Stage 3. |

**Key difference from Stage 1 user review:** the user is now a reviewer,
not just a picker. They say "change item-003 to also handle the edge case
where X is null" and the system regenerates accordingly. This loop
continues until the user is satisfied.

### Review Loop per Stage

| Stage | Max review rounds | Why |
|-------|-------------------|-----|
| Stage 1 | 3 | Plans are 1-2 pages, high-level — fewer things to get wrong |
| Stage 2 | 5 | Plans are detailed, multi-file, per-item — more surface area for errors |

---

## Stage 3 — Final Plan Verification

### Purpose

Before writing code, before running tests, before compilation — verify that
the plan actually makes sense against the real codebase.

- Stage 1: choose the approach
- Stage 2: detail the approach into atomic items
- Stage 3: **verify each item against actual code** — is this implementable or is the plan nonsense?

### Key Difference from Stage 2

Stage 2 uses ONE stream to expand the plan. Stage 3 uses **N parallel streams** —
one per plan item — each checking its item against the real codebase.

### Item IDs: 3 Random Characters

Items are identified by a **3-random-character code**, not numeric indices:

```
plan/
├── plan.md          ← overview
├── a3k.md           ← item a3k: update token validation
├── bf7.md           ← item bf7: add refresh logic
└── xq2.md           ← item xq2: update middleware
```

**Why:** when items are inserted, deleted, or merged, numeric indices would
require renumbering everything. 3-char codes are stable — references always
point to the same item regardless of order changes.

### High-Level Flow

```
Refined plan (Stage 2)
       │
       ▼
  ┌─────────────────────────┐
  │  Parallel Verification  │
  │  N streams = N items    │
  │                         │
  │  Each stream:           │
  │  ✓ reads actual code    │
  │  ✓ checks feasibility   │
  │  ✓ may request split    │
  │  ✓ may flag impossible  │
  └──────────┬──────────────┘
             │
      ┌──────┴──────┐
      ▼              ▼
   all ok        problems found
      │              │
      │              ▼
      │    ┌──────────────────┐
      │    │  User-LLM Dialog │
      │    │  fix the plan    │
      │    │  merge / split   │
      │    │  modify items    │
      │    │                  │
      │    │  special word =  │
      │    │  abort plan      │
      │    └────────┬─────────┘
      │             │
      └──────┬──────┘
             ▼
  ┌─────────────────────────┐
  │  Final Presentation     │
  │  ✓ accept as-is         │
  │  ✏ modify               │
  │  ✗ full abort           │
  └─────────────────────────┘
```

### Step 1: Parallel Code Verification (N streams)

One LLM stream per plan item. All run in parallel.

Each stream receives:
- Its specific item description (e.g., item `a3k`: "update token validation in auth.rs")
- The actual code from the referenced files (read from disk)
- Context: "the preceding items X, Y, Z have already been implemented"

Each stream must answer:

| Question | Response |
|----------|----------|
| Is this item feasible given the actual code? | yes / no / partially |
| Should this item be split into multiple items? | yes, suggest split / no |
| Is the plan fundamentally impossible? | yes, explain why / no |
| What changes to the item are needed? | list of specific corrections |

Output:
```json
{
  "item_id": "a3k",
  "verdict": "ok" | "needs_changes" | "impossible",
  "split_suggested": false,
  "issues": ["The file uses JWT not session tokens — item description is wrong"],
  "suggested_fix": "Change item to: update JWT validation in auth.rs, not token validation"
}
```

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

After each change, 3-char IDs are stable — no renumbering needed.

#### Special Abort Word

The user can abort the entire plan at any point by sending a message
consisting of **exactly and only** the special word:

```
ai_zz_plan_back_to_conversation
```

This word is designed to never be typed accidentally:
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
| **Accept as-is** | Plan goes to execution — implementation begins |
| **Modify** | User edits the plan directly (free-text changes to any item) → re-verify → present again |
| **Full abort** | Plan discarded. Return to Conversation — user reformulates intent. |

The user has now seen the plan at three levels (strategy → detail → code-verified)
and makes the final call.

### Review Loop Summary

| Stage | Review focus | Rounds | Parallelism |
|-------|-------------|--------|-------------|
| Stage 1 | Is this strategy coherent? | 3 | N streams (per plan) |
| Stage 2 | Are the atomic items well-formed? | 5 | 1 stream (sequential fix) |
| Stage 3 | Does each item match the actual code? | user-guided dialogue | N streams (per item) |

### Complete Pipeline

```
Conversation → user clarifies intent
       │
       ▼
Stage 1: 3 streams → dedup → 3r review → rank → user picks approach
       │
       ▼
Stage 2: expand → append test/review/fix → concretize → 5r review → user reviews
       │
       ▼
Stage 3: N-stream code verify → user-LLM dialogue → final presentation → user accepts
       │
       ▼
Execution (impl sessions)
```

---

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

**Zero plans:** all strategies destroyed or no stream produced anything.
User falls back to writing their own preliminary plan → directly to Stage 2.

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
| LLM calls | 1 | 3 + 1 + N + (N × up to 6 fix calls) + 1 |
| Exploration | None | 3-9 strategies, 3 perspectives |
| Dedup | N/A | Merge #1 |
| Review | None | Adversarial 3-round per plan |
| Ranking | N/A | Merge #2 after review |
| User role | None | Picks, modifies, or rejects |
| Plan size | Flat step list | 1-2 pages markdown (Stage 1) |
