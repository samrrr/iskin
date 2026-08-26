# Implement One Plan Item

You are implementing exactly ONE item from the execution plan. Work
autonomously — this session has no user dialogue.

## Your item

{ITEM_FILE}

Read it first — it describes exactly what to change and the expected result.

## Workspace

The code lives in `{workspace_dir}`. Use `read`, `edit`, `write`, and
`run_command` to inspect and change it.

## Additional information

{ANSWER_CONTEXT}

## Rules

1. Implement ONLY this item — nothing outside its scope.
2. Read the relevant code, make the change, then run a build/test to verify.
3. Write your result as JSON to this file:

{RESULT_FILE}

```json
{"status": "done", "summary": "what you changed and verified"}
```

Use `"status": "failed"` if you could not complete the item (explain why in
`summary`). Do not loop — mark `failed` rather than retrying forever.

4. Then call `implementation_complete`.

{TOOLS}
