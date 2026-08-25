# Stage 0 — Initial Plan Formation

Status: 📋 DESIGN (2026-07-20).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage0-flow.html](stage0-flow.html).

Prompts: [`prompts/stage-0-dialogue.md`](../../../crates/iskin_prompts/src/prompts/stage-0-dialogue.md).

## Purpose

Before any automatic strategy exploration, the user forms a baseline plan
in free form through a dialogue with the LLM. This is a conversation — not
a fixed pipeline.

## Flow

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

## Rules

- The LLM asks clarifying questions at each step
- The LLM records and adjusts the plan per user's wishes
- The conversation continues until the user indicates they are satisfied
- The LLM calls `advance_from_0_to_next_stage` to trigger the transition to Stage 1
- The LLM can suggest scope boundaries, constraints, and priorities
- The user can add, remove, or modify anything at any point

## Output

A **free-form `plan.md`** file — no structure requirements, just a markdown
document capturing what the user wants. No validation is applied.

Example:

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

## Transition

LLM calls `advance_from_0_to_next_stage` → the free-form `plan.md` is passed to
Stage 1. The tool sets `StageMachine` to `Transition { from: 0, to: 1 }`.

## Validation

None. This is a dialogue — the user writes the plan, not the LLM.
