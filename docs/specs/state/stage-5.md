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
  └──────────┼──────────┘
             │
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

**Trivial and minor findings** are fixed automatically — no user involvement.

**Medium and complex findings** are flagged for user input. The system
presents the ambiguous case to the user. User decides: fix automatically /
fix with specific instructions / ignore.

The user responds when ready — there is no orchestrator in Stage 5, this
is a fire-and-forget pipeline.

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
| User involvement | Decides on plan | Asked for ambiguous fixes |
