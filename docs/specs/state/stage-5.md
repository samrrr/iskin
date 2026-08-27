# Stage 5 — Cleanup

Status: 📋 DESIGN (2026-07-21).
Part of: [Planning Architecture](architecture.md).
Diagram: [stage5-flow.html](stage5-flow.html).

Prompts: [`prompts/stage-5-review.md`](../../../crates/iskin_prompts/src/prompts/stage-5-review.md).

## Purpose

After plan execution, clean up the solution and re-check for errors that are
typical of LLM-generated code:

- Unused variables and imports
- Unfinished classes, structs, or functions
- Code pieces that are written but never connected (dead code)
- Comments referencing the plan (e.g., "// as planned in item a3k")
- Leftover debug prints, todo markers, placeholder comments
- Inconsistencies between files (function renamed in one place but not another)
- Missing error handling added in one path but forgotten in another

This is NOT a logic review (that was Stage 2/3). This is a **cleanliness and
completeness pass** — mechanical errors that LLMs consistently produce.

## Input

The repository state after Stage 4 execution — modified code on disk.

## Flow

```
Repository after execution (Stage 4)
       │
       ▼
  ┌──────────────────────────┐
  │  N reviewer sessions     │  5-10 parallel
  │  Each scans the codebase │
  │  Creates review report   │
  └──────────┬───────────────┘
             │  N reports
             ▼
  ┌──────────────────────────┐
  │  Merge session            │  1 session
  │  Combines N reports      │
  │  Deduplicates findings   │
  │  Produces 1 master report│
  └──────────┬───────────────┘
             │  master report (M items)
             │
  ┌──────────┼──────────┐
  │          │          │
  ▼          ▼          ▼
fix #1     fix #2     fix #M    M parallel impl sessions
  │          │          │
  │      question       │       ambiguous finding → `need_info`
  │          ▼          │
  │  ┌────────────────┐ │
  └─▶│ Dialogue session│◀┘      1 session, the only one talking to the user
     │  asks the user  │
     │  routes answers │──────▶ spawns a new impl session
     │  spawns on req. │         when the user asks for extra fixes
     └────────┬────────┘
              │  answer → fix session resumes
              ▼
  ┌──────────────────────────┐
  │  Clean repository        │
  └──────────────────────────┘
```

## Steps

### Step 1: Parallel Review (5-10 sessions)

N reviewer sessions (5-10) run in parallel. Each receives the full
repository state and scans for LLM-typical cleanliness issues.

Each reviewer produces a report — a list of findings:

```json
{
  "findings": [
    {
      "id": "f1",
      "file": "crates/iskin_core/src/auth.rs",
      "line": 42,
      "severity": "trivial" | "minor" | "medium",
      "type": "unused_variable" | "unfinished_code" | "dead_code" | "plan_comment" | "debug_leftover" | "inconsistency" | "missing_error_handling" | "other",
      "description": "Variable `temp_token` is assigned but never read",
      "suggested_fix": "Remove the variable assignment"
    }
  ]
}
```

**Finding types:**

| Type | Example |
|------|---------|
| `unused_variable` | Variable assigned but never read |
| `unfinished_code` | Struct with fields but no impl, function body is `todo!()` |
| `dead_code` | Function defined but never called anywhere |
| `plan_comment` | `// item a3k: update validation` — plan artifact |
| `debug_leftover` | `println!("DEBUG: ...");`, `dbg!()` |
| `inconsistency` | Function renamed in auth.rs but old name still used in middleware.rs |
| `missing_error_handling` | `.unwrap()` on a fallible operation added during plan |
| `other` | Anything else that looks sloppy |

### Step 2: Merge Reports

One LLM session. Receives all N review reports and does exactly ONE thing:
remove duplicates. Multiple reviewers may flag the same issue — the merge
identifies near-duplicates and keeps the best-described version.

**NO filtering, no ranking, no false-positive removal at this stage.**
Just dedup.

Output: a single master report — a deduplicated, cleaned-up list of findings.

### Step 3: Fix Each Finding

For each finding in the master report, an impl session is spawned (M parallel).
Each session receives:
- The specific finding (file, line, description, suggested fix)
- The current repository state
- Directive: fix ONLY this finding

Impl sessions are `Internal` — they never talk to the user directly.

**Trivial and minor findings** are fixed automatically — no user involvement.

**Medium and complex findings** are escalated: instead of editing code, the
impl session calls `need_info` with its question. The question goes to the
dialogue session (see below), which asks the user. When the answer comes back,
the impl session resumes — either fixing as instructed, or skipping the finding
if the user said to ignore it.

A medium-severity finding's fix session is spawned **without** `edit` and
`write` tools: it can read code and ask, or report that nothing needs changing.
It keeps `run_command`, because reading code here means running scripts (grep,
cargo) — which also means a determined session could write through the shell,
so "ask, don't guess" is an instruction backed by a missing-tool hint, not an
absolute guarantee. The full toolset is granted only when the session is
re-spawned with the user's answer.

User decides: fix automatically / fix with specific instructions / ignore.

### The Dialogue Session

One `Dialogue` session is spawned together with the fix sessions. It is the
**only** session in Stage 5 that talks to the user. Its three jobs:

1. **Relay questions.** A fix session escalates via `need_info` → the dialogue
   session presents the question to the user → the user answers when ready →
   the answer is routed back to the originating fix session (or the session is
   re-spawned with the answer as context).
2. **Discuss results.** The user can ask what was found and why a fix was
   applied. For this the dialogue session reads code and runs scripts; it has
   no `edit`/`write`/`delete` tools and delegates changes instead.
3. **Spawn new work.** When the user requests something the master report did
   not cover — an extra correction, a revert of a bad fix, "also rename this
   while you're here" — the dialogue session **spawns a new impl session** for
   it. It does not edit code itself.

It is **not** an orchestrator: it does not schedule fixes, does not order them,
and does not track their progress. Fixes run in parallel, fire-and-forget. The
dialogue session only carries user conversation, Q&A routing, and spawning
on demand.

The dialogue session does not block: while a question waits for the user, the
other fix sessions keep working. The user answers in their own time.

When the user is satisfied, the dialogue session calls
`advance_from_5_to_next_stage` — this ends the pipeline.

### User-Requested Fixes

The master report is not the final word — the user may want more. Anything the
user asks for during the dialogue becomes a new `Internal` impl session, spawned
by the dialogue session:

```
User: "the fix in auth.rs broke the naming — put `session_token` back"
       │
       ▼
Dialogue session ──spawn──▶ impl session (Internal)
       ▲                         │  fixes ONLY that request
       └───── need_info ───────┘  (may escalate back if ambiguous)
```

Rules:

- **The dialogue session never writes code.** Editing is always delegated to an
  impl session. This keeps one rule across the whole pipeline: code is changed
  by `Internal` sessions, users are talked to by `Dialogue` sessions.
- Each request gets **its own** impl session with a narrow directive — same
  shape as a report finding: what to change, where, why.
- A user-requested impl session is an ordinary fix session: it runs in parallel
  with the others and can escalate via `need_info` if the request turns out to
  be ambiguous.
- Requests are recorded next to the findings (see below) so the audit trail
  covers work the reviewers never proposed.

### Question and Request Files

Escalated questions, the user's answers, and user-requested fixes are persisted
so a restart loses nothing:

```
storage/state/plan/stage_5/
├── reports/            # N raw reviewer reports + master report
├── requests/
│   └── {request_id}.json   # { request_id, request, spawned? }
└── questions/
    └── {finding_id}.json   # { finding_id, question, answer?, resumed? }
```

The flags are how the stage keeps its handovers exactly-once, while leaving the
whole exchange on disk for audit:

| File state | Meaning |
|---|---|
| no `answer` | question still open — the dialogue session presents it (again, after a restart) |
| `answer`, no `resumed` | answered — the stage re-spawns the fix session with it, then sets `resumed` |
| `answer` + `resumed` | already handed over — never replayed |
| no `spawned` | new user request — the stage spawns an impl session, then sets `spawned` |

A malformed or half-written sidecar is logged and skipped; it never takes the
stage down.

### Complex Cases Requiring User Input

- Inconsistency where it's unclear which version is correct
- Dead code that MIGHT be used by external consumers
- Unfinished code where the intent is ambiguous
- Anything the fix session can't resolve with confidence

## Output

Clean repository — LLM artifacts removed, code coherent and complete.

## Comparison with Stage 2/3 Review

| Aspect | Stage 2/3 Review | Stage 5 Cleanup |
|--------|-----------------|-----------------|
| When | Before execution | After execution |
| What | Plan coherence, feasibility | Code cleanliness, completeness |
| Finds | Logical flaws, impossible plans | Unused vars, dead code, plan comments |
| Coverage | Plan documents | Actual code on disk |
| User involvement | Decides on plan | Asked for ambiguous fixes, via the dialogue session |

## Comparison with Stage 4 Escalation

Both stages escalate the same way — an impl session cannot reach the user, so it
hands the question to a `Dialogue` session. The difference is what that dialogue
session is responsible for:

| Aspect | Stage 4 orchestrator | Stage 5 dialogue session |
|--------|---------------------|--------------------------|
| Schedules work | Yes — items run one at a time, in plan order | No — fixes run in parallel, fire-and-forget |
| Tracks progress | Yes — status column in `plan.md` | No |
| Relays questions | Yes — `ℹ️ need info` | Yes — `need_info` |
| Spawns impl sessions | Yes — one per plan item | Yes — one per user request |
| Writes code itself | No | No |
| Terminal tool | `advance_from_4_to_next_stage` | `advance_from_5_to_next_stage` |
