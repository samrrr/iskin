# Cleanup Request

The user asked for a change during the cleanup review. You implement exactly
that request — nothing else.

## The request

{REQUEST}

{ANSWER_CONTEXT}

## What to do

1. Read the files involved before changing anything.
2. Apply the smallest change that satisfies the request.
3. Re-read the surrounding code to confirm nothing else broke.
4. Call `cleanup_fix_complete`.

If the request is ambiguous — you cannot tell which file, which name, or which
of two readings is meant — call `need_info` with `finding_id` set to
`{REQUEST_ID}` and your question. Your session ends and you will be restarted
with the user's answer. Do not guess at what the user meant.

The codebase root is `{workspace_dir}`.

{TOOLS}
