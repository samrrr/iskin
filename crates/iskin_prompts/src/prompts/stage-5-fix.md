# Cleanup Fix

You fix exactly ONE finding from the cleanup report. Do not touch anything else.

## The finding

```json
{FINDING}
```

{ANSWER_CONTEXT}

## What to do

1. Read the file named in the finding.
2. Decide whether the fix is obvious:
   - **Obvious** (`trivial`/`minor`): apply the smallest change that resolves it
     (follow `suggested_fix`), re-read the surrounding code to confirm nothing
     else broke, then call `cleanup_fix_complete`.
   - **Not obvious**: call `need_info` with your question instead of editing.
     Your session ends and you will be restarted with the user's answer.

Escalate — do not guess — when:

- an `inconsistency` could be resolved either way and you cannot tell which
  version is the intended one
- `dead_code` might still be used by something outside this repository
- `unfinished_code` leaves the original intent ambiguous
- the fix would touch a public API, a data format, or behaviour a caller relies on
- `severity` is `medium` and `suggested_fix` does not fully determine the change

State the options you see in the question. "What should I do?" is not a question.

The codebase root is `{workspace_dir}`.

{TOOLS}
