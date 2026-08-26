# Stage 1 — Strategy Generation

Status: 📋 DESIGN (2026-07-20).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage1-flow.html](stage1-flow.html).

Prompts: [`prompts/stage-1-strategy.md`](../../../crates/iskin_prompts/src/prompts/stage-1-strategy.md), [`prompts/stage-1-dedup.md`](../../../crates/iskin_prompts/src/prompts/stage-1-dedup.md), [`prompts/stage-1-review.md`](../../../crates/iskin_prompts/src/prompts/stage-1-review.md), [`prompts/stage-1-fix.md`](../../../crates/iskin_prompts/src/prompts/stage-1-fix.md), [`prompts/stage-1-rank.md`](../../../crates/iskin_prompts/src/prompts/stage-1-rank.md).

## Purpose

Given a free-form user plan, explore 3 strategic perspectives in parallel,
deduplicate, review, rank, and let the user choose the best approach.

## Input

The free-form `plan.md` from Stage 0.

## Output Format

Each strategy is a **simple markdown document** with a strict structure:

```markdown
# [Title]

## Plan

### 1. First item — what to do
### 2. Second item — what to do
### 3. ...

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
- MUST have a `## Plan` section with `### N. ` items, numbered **sequentially from 1**
- MUST have a `## Pros` section (non-empty — at minimum "none identified")
- MUST have a `## Cons` section (non-empty — at minimum "none identified")
- Missing/misnumbered section → malformed → the `strategy_generation_complete`
  tool rejects it with a specific error; the LLM fixes and retries.

## Flow

```
Stage 0 plan (free form)
       │
       ▼
  ┌─────────────────────┐
  │  Stage 1: Strategy  │
  │                     │
  │  3 parallel sessions │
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
  │       User-LLM dialogue
  │       → select/modify
  └─────────────────────┘
```

## Steps

### Step 1: Parallel Strategy Generation (3 sessions)

All three share the same **system prompt**. They differ only in the
**goal directive** appended to the user's request.

| Session | Directive | Output |
|--------|-----------|--------|
| **Minimal Fix** | "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects." | 1-3 strategies |
| **Balanced** | "Find 1-3 **reasonable solutions** that balance effort and quality. Pragmatic, well-scoped." | 1-3 strategies |
| **Deep Fix** | "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements." | 1-3 strategies |

Rules:
- Minimum 1 strategy, maximum 3 per session
- If a session cannot find a viable strategy, returns empty list (valid)
- Structure validation applies — up to 20 retries per output
- Each strategy is ~1-2 pages of markdown, words only, no code

### Step 2: Merge #1 — Deduplication Only

One LLM call. Receives all strategies from all 3 sessions.

Does exactly ONE thing: remove near-duplicates. Keeps the best-worded version
of each unique approach.

**NO ranking at this stage.** Plans have not been reviewed yet.

### Step 3: Parallel Review + Fix Loop

N parallel review sessions — one per deduplicated plan.

Each reviewer receives **only the plan**. One job: catch LLM nonsense.

| Verdict | Meaning |
|---------|---------|
| `ok` | Plan is coherent — no nonsense |
| `fixable` | Plan has errors but salvageable |
| `destroy` | Fundamentally impossible — eliminate |

Fix loop: exactly **3 rounds** (review → fix → review → fix → review).
Each round = fresh LLM session from scratch.

**After Round 3:**

| Verdict | Result |
|---------|--------|
| `ok` | Plan is clean |
| `fixable` | Plan survives with errors attached — shown to user with reviewer notes |
| `destroy` | Plan eliminated |

### Step 4: Merge #2 — Ranking

**Isolated scoring, then code-computed rank.** Each surviving plan is scored
in its own LLM call (no comparison to siblings — avoids position bias).

Each call scores the plan on **four rubric axes** (0–10, each with a
one-sentence rationale):
- `goal_alignment` — how well the plan solves the user's task
- `correctness` — technical soundness, adherence to standards
- `complexity` — effort/time to implement
- `danger` — risk if implemented wrong

The full 0–10 anchors per axis live in `stage-1-rank.md`. The code, not the
LLM, computes the rank:

`overall = 2·goal_alignment + 2·correctness − 1·complexity − 2·danger`

Highest `overall` first; flagged plans keep their reviewer-note flag.

### Step 5: User Dialogue — Plan Selection

A **dialogue session** is spawned — same pattern as Stage 0. The session's
system prompt includes the ranked list of strategies with their rank,
overall score, and the four axis scores with rationales.

The user discusses the options with the LLM in free-form natural language:
- "I like plan #2, but can we add error handling from plan #1?"
- "Modify plan #3 to also cover the database migration."
- "Plan #1 is perfect, proceed."

The LLM asks clarifying questions, records modifications, and calls
`advance_from_1_to_next_stage` when the user is satisfied. The chosen plan
(with any user-requested modifications) is saved to
`storage/state/plan/stage_1/plan.md` before transition.

The dialogue session is **current** — the WebUI renders its transcript.

**Zero plans survive review:** the dialogue session presents this to the
user. The LLM and user can write a new plan from scratch in the dialogue.
Rejecting everything and restarting from stage 0 is handled by the
system-level stage switch, not by Stage 1.
