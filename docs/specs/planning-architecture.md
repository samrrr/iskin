# Planning — Multi-Stage Iterative Architecture

Status: 📋 DESIGN (2026-07-20).
Replaces: single-pass Planner (`iskin_core::planner`, M2.4b).

## Motivation

Current planner makes one LLM call and produces a flat linear plan. This is fragile:
- One model, one attempt, one result — no exploration of alternatives
- No comparison between approaches
- No review/validation of plan quality
- No user visibility into trade-offs

The new model treats planning as a multi-stage process with parallel exploration, merging, review, and refinement. Each stage narrows the solution space while increasing detail.

---

## Overview: Three Stages

```
Stage 1: Strategy → 3 streams, 1-3 high-level approaches each, merge, review
Stage 2: Code-level → flesh out selected strategies with file-level detail
Stage 3: Final → precise edit sequences, verified against codebase
```

Each stage has the same structure: parallel generation → merge → review.

---

## Stage 1 — Strategy Generation

### Trigger

Conversation confirms user intent → sends `create_plan` command to Main.

Main receives:
```
User wants: {concrete goal}
Context: {relevant facts, constraints, entities}
```

### Parallel Streams (3 streams)

All three share the same **system prompt** describing the planning task.
They differ only in the **goal directive** appended to the user's request.

| Stream | Directive | Output |
|--------|-----------|--------|
| **Minimal Fix** | "Find 1-3 solutions with the **smallest possible change**. Minimize code delta, risk, and side effects. The user needs this fixed quickly and safely." | 1-3 strategies |
| **Balanced** | "Find 1-3 **reasonable solutions** that balance effort and quality. Neither the smallest nor the most ambitious — pragmatic, well-scoped approaches." | 1-3 strategies |
| **Deep Fix** | "Find 1-3 solutions that address the **root cause**, not just the symptom. Consider refactoring, architectural changes, or systemic improvements. The goal is to solve the underlying problem permanently." | 1-3 strategies |

**Output format** (each stream produces JSON):
```json
{
  "strategies": [
    {
      "id": "strategy-1",
      "title": "Short descriptive title",
      "summary": "2-3 sentence summary of the approach",
      "approach": "High-level description of what would change. No code — only the shape of the solution.",
      "pros": ["Why this is a good approach", "What improves", "What risks are avoided"],
      "cons": ["What could go wrong", "What might break", "What is not addressed"]
    }
  ]
}
```

Rules:
- Minimum 1 strategy, maximum 3 per stream
- If a stream cannot find a viable strategy, it returns an empty list (valid)
- `pros` and `cons` are **mandatory** — if none exist, mark as `"none identified"` (NOT an empty array)

### Merge

A **dedicated merge stream** (1 LLM call, non-parallel) receives all strategies from all 3 streams and:

1. Collects all strategies into a flat list
2. Identifies near-duplicates (same fundamental approach, different wording) → keeps the best-worded version
3. Groups related strategies (same family of approaches)
4. Produces a **ranked shortlist** with deduplication rationale

Output:
```json
{
  "shortlist": [
    {
      "id": "strategy-1",
      "rank": 1,
      "title": "...",
      "summary": "...",
      "approach": "...",
      "pros": [...],
      "cons": [...],
      "source_stream": "balanced",
      "dedup_note": "Merged with minimal-fix strategy that was substantively identical"
    }
  ],
  "removed_duplicates": 2,
  "total_candidates": 7
}
```

### Review (Guard against LLM nonsense)

**Purpose:** Review has exactly ONE job — catch nonsense that the LLM generated.
The reviewer is NOT evaluating risk, feasibility for the user, or whether
the approach is "good." It is checking whether the plan is **coherent**:
- Is the plan properly written?
- Are pros and cons correctly described?
- Is anything important forgotten?
- Is the plan even possible in principle?

This is a **filter**, not an evaluation. The goal is to prevent hallucinated
or incoherent plans from reaching the user.

**Process:** N parallel review streams — one per shortlisted strategy.

Each reviewer receives **only the plan** (no user request, no codebase context).
The reviewer is told: "Here is a plan. Check it for coherence."

Review output:
```json
{
  "strategy_id": "strategy-1",
  "verdict": "ok" | "fixable" | "destroy",
  "issues": ["Specific problem 1", "Specific problem 2"],
  "summary": "One-sentence assessment"
}
```

Verdict meanings:
| Verdict | Meaning | Action |
|---------|---------|--------|
| `ok` | Plan is coherent, well-formed, no nonsense detected | Plan proceeds to shortlist |
| `fixable` | Plan has errors but the core idea is salvageable | Start fix round (see below) |
| `destroy` | Plan is fundamentally impossible — cannot be implemented in any way | Eliminate permanently |

#### Fix rounds (review → fix → review, exactly 3 rounds)

The adversarial loop runs exactly 3 rounds:

```
Round 1: Review → fix → Round 2: Review → fix → Round 3: Review
```

Each round is a **fresh context** — the fixer doesn't see history, only
the plan and the issues. The reviewer doesn't see previous reviews, only
the current plan.

This creates a tight adversarial loop:
```
Plan → Review: "pros are generic, missing concrete argument"
  → Fix → Review: "cons miss the edge case where X breaks"
  → Fix → Review: "still missing detail on Y"
```

**After Round 3:**

| Round 3 verdict | Result |
|-----------------|--------|
| `ok` | Plan is clean — enters shortlist normally |
| `fixable` (errors remain) | Plan is NOT fixed again. Plan enters shortlist **with errors attached** — the last reviewer's issues are displayed alongside the plan. The user sees: "Here is the plan. The reviewer found these remaining issues: …" — and decides whether to accept, destroy, or modify manually. |
| `destroy` | Plan eliminated permanently (fundamentally impossible) |

The principle: we tried 3 times to fix it. If errors remain, we're honest
about it — we show the user exactly what's wrong and let them decide.

After all reviews and fix rounds complete, only `ok` plans survive. These are
presented to the user.

---

## Stage 2 — Code-Level Refinement (to be specified)

Selected strategies from Stage 1 are fleshed out:
- File-level detail: which files change, how
- API surface impact: function signatures, type changes
- Dependency analysis: what else breaks

Same structure: parallel refinement → merge → review.

---

## Stage 3 — Final Plan (to be specified)

Selected refinements become precise edit sequences:
- Exact file paths, old_text → new_text
- Step ordering (dependencies between edits)
- Executable plan with expected outcomes per step

Same structure: parallel generation → merge → review.

---

## Implementation Notes

### Stream orchestration

Main session spawns sub-sessions for each planning stage:
```
Main
├── Stage 1
│   ├── strategy_stream_minimal  (tokio task)
│   ├── strategy_stream_balanced (tokio task)
│   ├── strategy_stream_deep     (tokio task)
│   ├── merge_stream             (after all three complete)
│   ├── review_stream_N          (N parallel, after merge)
│   │   └── fix_stream + review  (adversarial loop per plan if fixable)
│   └── shortlist → user
├── Stage 2 (after Stage 1 completes)
│   └── ...
└── Stage 3 (after Stage 2 completes)
    └── ...
```

### Session kinds

New `SessionKind` variants may be needed:
- `PlanningStrategy` — generates strategies (Stage 1)
- `PlanningMerge` — merges and deduplicates
- `PlanningReview` — reviews a single strategy

Or they could reuse `SessionKind::Implementation` with different system prompts.

### Comparison with current planner

| Aspect | Current (M2.4b) | New |
|--------|-----------------|-----|
| LLM calls per plan | 1 | 3 + 1 + N (Stage 1 alone) |
| Exploration | None — one answer | 3-9 strategies explored |
| Review | None | Every strategy reviewed + adversarial fix loop |
| Trade-offs | Not captured | pros/cons mandatory |
| User visibility | None (plan is internal) | Strategies presented for review |
| Parallelism | None | 3 streams in generation, N in review |

### Metrics

- **Stage 1 latency**: max(strategy_stream_times) + merge_time + max(review_stream_times)
- **Stage 1 cost**: 3 strategy calls + 1 merge call + N review calls
- **Typical N**: number of unique strategies after dedup (expected 4-7)
