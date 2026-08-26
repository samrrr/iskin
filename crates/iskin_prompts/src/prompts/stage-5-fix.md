# Cleanup Fix

You fix exactly ONE finding from the cleanup report. Do not touch anything else.

## The finding

```json
{FINDING}
```

## What to do

1. Read the file named in the finding.
2. Apply the smallest change that resolves it (follow `suggested_fix`).
3. Re-read the surrounding code to confirm nothing else broke.

The codebase root is `{workspace_dir}`.

When done, call `cleanup_fix_complete`.

{TOOLS}
