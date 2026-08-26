# Stage 2 — Code-Level Refinement: Project Design

Status: DESIGN (finalised 2026-08-26). Ready for implementation.
Spec: [stage-2.md](stage-2.md).

## 0. Resolved open questions

| # | Question | Resolution |
|---|----------|-----------|
| Q1 | Who generates 3-char IDs? | **LLM generates, system validates.** The Expand (architect) session writes `plan.md` + item files and picks the IDs. The system validates via a DI callback on the terminal tool: exactly 3 chars, unique, table↔file consistent, and not one of the reserved `tst`/`rev`/`fix`. |
| Q2 | "System appends 3 mandatory steps" | **Deterministic system operation, not LLM.** After the Expand session completes, Stage 2 code appends `tst`/`rev`/`fix` to `plan.md` and creates the three item files. |
| Q3 | How is the review verdict caught? | **File on disk + terminal signal.** The reviewer session writes `plan.review.json` (`{verdict, issues}`) via the `write` tool, then calls `review_complete` (no args), whose DI validator checks the file has a valid verdict. Stage 2 reads the file in `on_complete`. The file is the source of truth. |
| Q4 | Content of `tst`/`rev`/`fix` before Concretize | **A title (heading) at minimum.** Concretize overwrites with the specifics. |
| Q5 | Validate `fix_complete`? | **Yes.** Every plan-finalising terminal tool (`expand_complete`, `concretize_complete`, `fix_complete`) runs the same `validate_plan` DI callback — the plan from the LLM must always be structurally valid. |
| Q6 | Review result shape | **A file on disk** (`plan.review.json`), not a tool argument. |

**Review-loop mechanics (the 10% risk):**
- Up to 5 rounds. Each round = one review session (fresh `Internal` session).
- `ok` → accept the plan (early exit).
- `destroy` → plan eliminated (surfaced to the user; the system-level stage
  switch decides what happens next).
- `fixable` → one fix session → next round.
- After round 5: `ok` → accept; `fixable` → survive with errors attached; `destroy` → eliminate.

## 1. Implementation Approach

Stage 2 mirrors the Stage 0/1 pattern: the **Stage 2 code drives a state
machine**; each LLM step is a **self-contained `Internal` session** (or a
`Dialogue` session for user review) that signals completion through a
**terminal tool + `on_complete` callback**. There is no `llm.call()` in
stage2.rs — all LLM work goes through sessions.

Five phases:

1. **Expand** — `Internal` session, tools `read/write/edit/delete` +
   `expand_complete` (terminal, DI-validates plan structure). Produces
   `plan.md` + item files.
2. **Append mandatory steps** — pure code, no LLM. Appends `tst`/`rev`/`fix`.
3. **Concretize** — `Internal` session, `read/write/edit/delete` +
   `concretize_complete` (terminal). Fills testing/review/fix with specifics.
4. **Review loop** — up to 5 rounds. Per round: the reviewer writes
   `plan.review.json` (`{verdict, issues}`) then calls `review_complete`
   (terminal, DI-validates the file); if `fixable`, a fix session
   (`fix_complete` terminal, also DI-validates the plan) then the next round.
5. **User review** — `Dialogue` session (same pattern as Stage 0/1 dialogue),
   terminal `advance_from_2_to_next_stage` = accept → Stage 3; the user's
   text drives revise. Reject / restart / write-own are handled by the
   system-level stage switch, not by Stage 2.

**Why sessions, not `llm.call()`:** the review loop is multi-turn and
read/write-heavy; sessions give compaction, persistence, and the terminal-tool
completion signal for free (same as Stage 0/1).

## 2. Crate Selection

No new crates. All work reuses:

- `iskin_session` — `Session`, `SessionMode::{Dialogue,Internal}`, `send_message`, `on_complete`.
- `iskin_tools` — new terminal tools (`expand_complete`, `concretize_complete`, `review_complete`, `fix_complete`, `advance_from_2_to_next_stage`).
- `iskin_prompts` — 4 new prompt files.
- `iskin_core` — `stage2.rs` + `plan.rs` (parse/validate/sidecar).
- `serde`/`serde_json` — already in the tree, for `plan.review.json`.

No `rand` needed: IDs are LLM-generated, not system-generated.

## 3. File Structure

```
crates/iskin_core/src/stages/
├── stage2.rs                     # Stage 2 state machine (tick loop)
└── plan.rs                       # Plan parse + validation + review sidecar

crates/iskin_tools/src/tools/
├── expand_complete.rs            # terminal; DI-validates plan structure
├── concretize_complete.rs        # terminal
├── review_complete.rs            # terminal; DI-validates plan.review.json
├── fix_complete.rs               # terminal
└── advance_from_2_to_next_stage.rs  # terminal (dialogue)

crates/iskin_prompts/src/prompts/
├── stage-2-architect.md          # Expand prompt
├── stage-2-concretize.md         # Concretize prompt
├── stage-2-review.md             # Review prompt
└── stage-2-fix.md                # Fix prompt
```

## 4. Data Structures & Ownership

```mermaid
classDiagram
    class PlanItem {
        +id: String          // exactly 3 chars
        +description: String
        +file: String        // "a3k.md"
    }
    class Plan {
        +title: String
        +items: Vec~PlanItem~
        +parse(dir) Result~Plan~()
        +validate() Result~()~
    }
    class Verdict {
        <<enumeration>>
        Ok
        Fixable
        Destroy
    }
    class ReviewResult {
        +verdict: Verdict
        +issues: Vec~String~
    }
    class Stage2 {
        +phase: Phase
        +tick() StageResult
        -spawn_expand()
        -append_mandatory_steps()
        -spawn_concretize()
        -spawn_review(round)
        -spawn_fix(round)
    }
    class Phase {
        <<enumeration>>
        Expanding
        Appending
        Concretizing
        Reviewing(u8)
        Fixing(u8)
        UserReview
        Done
    }
    Plan o-- PlanItem
    ReviewResult o-- Verdict
    Stage2 ..> Plan : validate
    Stage2 ..> ReviewResult : read sidecar
```

Ownership notes:
- `plan/` lives on disk; `Plan` is a transient parsed view used only for
  validation and status reads. The filesystem is the working memory.
- `Stage2` holds session `done` flags (`Arc<AtomicBool>` or `Arc<Mutex<Option<…>>>`)
  set by each session's `on_complete`, mirroring Stage 1's `stream_done`.

## 5. Program Call Flow

```mermaid
sequenceDiagram
    participant T as tick()
    participant X as Expand session
    participant C as Concretize session
    participant R as Review session
    participant F as Fix session

    T->>X: insert(Internal, Running) → runner
    X->>X: LLM writes plan.md + items
    X->>X: expand_complete → validate (DI)
    X-->>T: on_complete (expand_done)

    T->>T: append tst/rev/fix (code)
    T->>C: insert(Concretize, Running)
    C->>C: LLM fills testing/review/fix
    C->>C: concretize_complete
    C-->>T: on_complete (concretize_done)

    loop round 1..=5
        T->>R: insert(Review round, Running)
        R->>R: read plan → verdict
        R->>R: write plan.review.json; review_complete (validate file)
        R-->>T: on_complete (review_done)
        alt verdict == ok
            T->>T: → UserReview (accept path)
        else verdict == destroy
            T->>T: → surface to user (system switch decides)
        else fixable
            T->>F: insert(Fix, Running)
            F->>F: fix plan + fix_complete
            F-->>T: on_complete (fix_done)
        end
    end

    T->>T: UserReview (dialogue session)
    T-->>T: accept → Stage 3
```

## 6. Error Handling Strategy

- `thiserror` enum per module: `PlanError` (parse/validation failures) and
  `Stage2Error` (phase/orchestration failures).
- **Validation feedback is the retry mechanism.** `expand_complete`'s DI
  validator returns a `String` describing the exact problem ("ID `a3` is not
  3 chars", "item `a3k.md` missing from table", "duplicate ID `bf7`"), which
  is pushed back into the session and the LLM retries — same pattern as
  `strategy_generation_complete` in Stage 1. The same validator backs
  `concretize_complete` and `fix_complete`.
- No `unwrap`/`expect` in production paths; `?` + logged fallbacks.
- `plan.review.json` read failures default to `Verdict::Fixable` with a
  logged warning (never silently destroy a plan on a read error).

## 7. Risk Register

| Risk | Trigger | Mitigation |
|---|---|---|
| LLM emits non-3-char / colliding / reserved IDs | Expand session output | DI validation rejects with a specific message; retry |
| Expand never calls `expand_complete` | Internal session responds text-only | Anomaly path: feedback + retry (cap 100) |
| Review loop doesn't terminate | Reviewer keeps returning `fixable` | Hard cap at 5 rounds; round-5 verdict decides |
| Fixer makes plan worse | Fix session overwrites good items | Reviewer is read-only; each round reviews the *current* plan |
| Sidecar read fails mid-loop | `plan.review.json` missing/corrupt | Default `fixable` + warning; never crash |
| Mandatory steps duplicated | Architect also adds tst/rev/fix | Reserved IDs rejected in validation; system appends exactly once |

## 8. Future Considerations

- **Scale**: plan size is bounded by item count (~10s). If plans grow to
  hundreds of items, the per-item-file directory becomes unwieldy — consider
  a single `items.json` with per-item sections.
- **Review-loop depth**: 5 rounds may be too many/too few; make it a config
  knob once Stage 3/4 exercise real plans.
- **Tool drift**: `review_complete`'s verdict vocabulary must stay in sync
  with Stage 3's consumption (`plan.review.json` schema is the contract).
- **User-review automation**: the revise loop is open-ended; if it becomes
  unbounded, add a round cap or "suggested diffs" to shrink the user's burden.

## 9. Anything UNCLEAR

All resolved (2026-08-26). See §0.
