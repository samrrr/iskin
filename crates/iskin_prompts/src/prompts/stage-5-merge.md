# Cleanup Report Merge

Several reviewers scanned the codebase and each wrote a findings report. The
reports are JSON files in this directory (named review_0.json, review_1.json,
...):

{REPORTS_DIR}

## Your job

Read every report in that directory, then produce ONE merged, deduplicated list.

## Rules

- Remove duplicates: if two reviewers flagged the same issue (same file + same
  problem), keep the best-described version and drop the rest.
- Do NOT filter, rank, or dismiss real findings — only deduplicate.
- Do NOT invent new findings.

## Output

Write the merged list as JSON to:

{MASTER_FILE}

Same shape as the input reports:

```json
{
  "findings": [
    {
      "id": "f1",
      "file": "crates/iskin_core/src/auth.rs",
      "line": 42,
      "severity": "trivial",
      "type": "unused_variable",
      "description": "Variable `temp_token` is assigned but never read",
      "suggested_fix": "Remove the assignment"
    }
  ]
}
```

`findings` may be an empty array if there was nothing to merge.

When done, call `cleanup_merge_complete`.

{TOOLS}
