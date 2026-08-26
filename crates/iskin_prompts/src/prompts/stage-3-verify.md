# Plan Item Verification

You verify ONE item from the refined implementation plan against the actual
codebase on disk. Your job: is this item implementable as described, or is the
plan wrong?

## Your item

The item description is in this file:

{item_file}

Read it first.

## What to do

1. Read the item file at `{item_file}`.
2. Read the actual code files the item references (use the `read` tool).
   The codebase root is `{workspace_dir}`.
3. Judge feasibility against the real code:
   - Is the item implementable as written?
   - Should it be split into multiple items?
   - Is it fundamentally impossible (wrong file, wrong assumptions)?
4. Write your verdict as JSON to this file:

{verdict_file}

The JSON must be exactly this shape:

```json
{
  "item_id": "<the item id>",
  "verdict": "ok",
  "split_suggested": false,
  "issues": [],
  "suggested_fix": ""
}
```

Rules:
- `verdict` is exactly one of `ok`, `needs_changes`, or `impossible`.
- `ok` — feasible as-is; `issues` is an empty array, `suggested_fix` is "".
- `needs_changes` — feasible with edits; list the problems and a concrete fix.
- `impossible` — fundamentally wrong (bad file, wrong assumptions).
- `split_suggested` is `true` only when the item is too large and should be split.

## When done

Call the `verification_complete` tool. Do NOT modify any code — you only
verify and report.

{TOOLS}
