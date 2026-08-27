# Planning — Multi-Stage Iterative Architecture

Status: 📋 DESIGN (2026-07-20).
Replaces: single-pass Planner (`iskin_core::planner`, M2.4b).

## Agent State Model

The agent has a **state** — the current planning stage it occupies.

- The agent is always in **one state** — either one of the planning
  stages (0–5), or a brief **transitional** state between stages.
  During transition, the agent is not in any stage.
- Transitions are pure data handoffs, under **100 ms**.
- The agent starts at **stage 0**.

```
  ┌───────┐   ┌───────┐   ┌───────┐   ┌───────┐   ┌───────┐   ┌───────┐
  │Stage 0│ → │Stage 1│ → │Stage 2│ → │Stage 3│ → │Stage 4│ → │Stage 5│
  └───────┘   └───────┘   └───────┘   └───────┘   └───────┘   └───────┘
       ↑                                                           │
       └──────────────── stage switch (system-level) ──────────────┘
```

Transitions (→) are fast data transformations — the output of one stage
becomes the input of the next. Jumping to another stage (including back to
stage 0) is a **system-level switch**, not a stage concern — see below.

### Stage Switch (system-level)

The pipeline is **strictly linear**: every stage has exactly one forward
transition (advance to the next stage). A stage never decides to go back,
restart, reject the plan, or jump to another stage — those are **not** stage
options.

Stage selection is a **switch that lives above the stages**. It can set the
current stage to any stage (0–5) at any time. This is how the user "rejects
and restarts" or "writes their own plan": the switch simply moves the
pipeline to the chosen stage, regardless of which stage produced the signal.

**Implemented** (`StageSwitch` in `crates/iskin/src/api.rs`). The switch is a
shared handle: the stage-machine loop reports the active stage and checks for
a jump request on every tick; the WebSocket handler issues jumps. A jump
takes priority over an ordinary `Advance`, and it also re-arms a finished
pipeline (`Done` idles instead of exiting). The Web UI exposes it as the
`Stage 0…5` buttons on the Stage tab, over the `stage` / `set_stage` WS
frames (see [`api-contract.md`](../api/api-contract.md)).

### Current Session

Each stage may designate one session as the **current session** — the one
that is interacting with the user. The WebUI renders this session's
transcript. The stage updates the current session pointer whenever user
interaction moves to a different session.

For example:
- Stage 0 — the dialogue session is current.
- Stage 1 — the plan-selection dialogue session is current.
- Stage 4 — the orchestrator session is current when it needs user input;
  otherwise an impl session may show its progress.

## Motivation

Current planner makes one LLM call and produces a flat linear plan. This is fragile:
- One model, one attempt, one result — no exploration of alternatives
- No comparison between approaches
- No review/validation of plan quality
- No user visibility into trade-offs

The new model treats planning as a multi-stage process with parallel exploration,
merging, review, and refinement. Each stage narrows the solution space while
increasing detail. **The user always has the final say.**

## Complete Pipeline

```
Stage 0: user-LLM dialogue → free-form plan.md
       │  (user says "Следующая стадия")
       ▼
Stage 1: 3 sessions → dedup → 3r review → rank → user-LLM dialogue finalizes
       │
       ▼
Stage 2: expand → +test/review/fix → concretize → 5r review → user reviews
       │
       ▼
Stage 3: N-session code verify → user-LLM dialogue → final presentation
       │
       ▼
Stage 4: orchestrator session → impl sessions per item → modified plan + code changes
       │
       ▼
Stage 5: cleanup → N review sessions → merge → per-finding fix (+ dialogue session for user Q&A) → clean repo
```

## Per-Stage Documents

| Stage | Document | Diagrams |
|-------|----------|----------|
| 0 — Initial dialogue | [`stage-0.md`](stage-0.md) | [`stage0-flow.html`](stage0-flow.html) |
| 1 — Strategy generation | [`stage-1.md`](stage-1.md) | [`stage1-flow.html`](stage1-flow.html) |
| 2 — Code-level refinement | [`stage-2.md`](stage-2.md) | [`stage2-flow.html`](stage2-flow.html) |
| 3 — Final verification | [`stage-3.md`](stage-3.md) | [`stage3-flow.html`](stage3-flow.html) |
| 4 — Plan execution | [`stage-4.md`](stage-4.md) | [`stage4-flow.html`](stage4-flow.html) |
| 5 — Cleanup | [`stage-5.md`](stage-5.md) | [`stage5-flow.html`](stage5-flow.html) |

## LLM Output Validation Rule

**Every LLM output must match the expected structure exactly.** If the LLM
produces malformed output (wrong schema, missing required fields, invalid
file format), the system rejects it with a specific error and the LLM must retry.

The LLM gets **20 attempts** to produce valid output. After 20 failures:
- The LLM is clearly broken
- Don't burn tokens further
- Emit a fatal error and stop the program

This applies to ALL stages — every LLM call that produces structured output.

## Review Loop Summary

| Stage | Reviews | Rounds | Parallelism |
|-------|---------|--------|-------------|
| 0 | None | N/A | N/A (dialogue) |
| 1 | N sessions (per plan) | 3 | Parallel reviews |
| 2 | 1 session | 5 | Sequential fix |
| 3 | N sessions (per item) | User-guided | Parallel verification |
| 4 | Manual (user) | As needed | Sequential (per item) |
| 5 | 5-10 sessions + merge | 1 pass | Parallel review, parallel fix |

## Output Validation per Stage

| Stage | Output | Validated? | Max retries |
|-------|--------|-----------|-------------|
| 0 | Free-form plan.md | No — user writes it | 0 |
| 1 | Strategy .md with #Title, ##Plan, ##Pros, ##Cons | Yes — must match structure | 20 |
| 2 | plan.md index + item-XXX.md files | Yes — index table + file count match | 20 |
| 3 | Verification JSON per item | Yes — valid verdict enum | 20 |
| 4 | Modified plan + code changes | No — output is repo state | — |
| 5 | Review reports + clean repo | Yes — report structure | 20 |

## Item IDs: 3 Random Characters

From Stage 2 onward, plan items are identified by a **3-random-character code**
(`a3k`, `bf7`, `xq2`), not numeric indices. When items are inserted, deleted,
or merged, 3-char codes are stable — no renumbering needed.

## Plan Count per Stage

| Stage | Plans/Items |
|-------|------------|
| 0 | 1 free-form plan.md |
| 1 | 3-9 strategies generated → up to 7 after dedup |
| 2 | 1 plan expanded into N items (3-char IDs) + 3 mandatory steps |
| 3 | Same N items verified against code |
| 4 | Same N items executed sequentially |
| 5 | M findings (from merge of N review reports) |

## Implementation Notes

### Session orchestration

```
Main
├── Stage 1
│   ├── strategy_session_minimal  ─┐
│   ├── strategy_session_balanced ─┤ parallel
│   ├── strategy_session_deep     ─┘
│   ├── merge_session             (dedup only, after all 3)
│   ├── review_session_N          (N parallel)
│   │   └── fix_rounds           (sequential per plan, max 3)
│   ├── merge_ranking_session     (rank survivors)
│   └── present to user → user decides
├── Stage 2 (after user accepts/modifies a plan)
│   ├── expand_session            (1 LLM → atomic items)
│   ├── concretize_session        (1 LLM → fill testing+review)
│   ├── review_loop              (5 rounds, sequential fix)
│   └── user reviews → accept / revise
├── Stage 3 (after Stage 2 completes)
│   ├── verify_session_N          (N parallel, one per item)
│   ├── user_llm_dialogue        (fix / merge / split items)
│   └── final presentation → user decides
├── Stage 4 (after user accepts)
│   ├── orchestrator_session     (manages plan execution)
│   ├── impl_session_N           (sequential, one per item)
│   └── user interaction via natural language
└── Stage 5 (after execution completes)
    ├── review_session_N         (5-10 parallel, scan code)
    ├── merge_session             (dedup only)
    └── fix_session_N            (M parallel, one per finding)
```

### Session kinds

Each planning stage defines its own session kinds internally.
`SessionKind` is an opaque tag — the registry does not know its meaning.
Stages set `kind` when creating sessions and use it for their own logic.

For the session data model, see
[`session-structure.md`](../../concepts/session-structure.md).

### Comparison with current planner

| Aspect | Current (M2.4b) | New |
|--------|-----------------|-----|
| Stages | 0 (user→planner→exec) | 5 (0–5) |
| Exploration | None | 3-9 strategies |
| Review | None | Adversarial per plan |
| User role | None | Decides at every stage |
| Validation | None | Structure enforced, 20 retries |
| Plan format | Flat step list | .md files per stage |
| Execution | 1 impl session | N impl sessions, orchestrator session |

## Stage Machine (code model)

```rust
trait Stage: Send + Sync {
    fn run(&mut self) -> StageResult;
}

enum StageMachine {
    Stage0(Stage0),
    Stage1(Stage1),
    Stage2(Stage2),
    Stage3(Stage3),
    Stage4(Stage4),
    Stage5(Stage5),
    Transition { from: u8, to: u8 },
}
```

`StageMachine` is a **singleton**. `SessionRegistry` is a **singleton**.

Each stage calls `SessionRegistry::global().spawn(...)` directly — no
context object passed around.

**Stage transitions are triggered by sessions**, not by the stage loop.
A session calls the `advance_from_0_to_next_stage` tool when it determines the
stage is complete:

- Stage 0 dialogue: LLM calls `advance_from_0_to_next_stage` when user says
  "next stage" (the tool is available in the dialogue session's toolset).
- Stage 4 orchestrator: calls `advance_from_0_to_next_stage` when all items
  are executed.

The tool sets `StageMachine` to `Transition { from: N, to: N+1 }`.
The main loop picks it up on the next iteration.

```rust
loop {
    let next = match &mut STAGE_MACHINE.lock() {
        StageMachine::Stage0(s) => s.run(),
        StageMachine::Stage1(s) => s.run(),
        // ...
        StageMachine::Transition { from, to } => {
            // UI shows the `from` stage during transition (<100ms).
            // Create the new stage struct and replace.
            create_stage(to)
        }
    };
    // apply transition
}
```

**During Transition**: the UI shows the previous stage's state. Transition
is under 100ms — if it hangs, it's a bug, not a user-visible state.
