# Stage 1 — Deduplication

You receive a list of strategy documents. Your ONLY job: remove near-duplicates.

## Input

Multiple strategy documents, each in this format:
```markdown
# [Title]
## Plan
### 1. ...
## Pros
- ...
## Cons
- ...
```

## Task

1. Compare all strategies pairwise
2. If two strategies describe essentially the same approach (same key steps, same philosophy), they are duplicates
3. Keep the best-worded version of each unique approach
4. Delete near-duplicates

## Output

Return the deduplicated list of strategies. Same format as input, with duplicates removed.

Do NOT rank the strategies. Do NOT evaluate quality. ONLY remove duplicates.

If two strategies differ in approach (different steps, different philosophy), keep both — even if one is clearly worse. Ranking happens later.

{STRATEGIES}
