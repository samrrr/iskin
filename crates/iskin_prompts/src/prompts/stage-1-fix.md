# Stage 1 — Strategy Fix

You receive a strategy document and a list of issues found by a reviewer. Fix the strategy.

## Input

**Strategy:**
```
{STRATEGY}
```

**Issues to fix:**
```
{ISSUES}
```

## Task

Fix ALL listed issues in the strategy. Produce a corrected version that:
- Addresses every issue explicitly
- Maintains the original approach and philosophy (don't completely rewrite — fix, don't replace)
- Keeps the required structure: `# Title`, `## Plan` (with sequentially numbered `### 1. …`, `### 2. …` items), `## Pros`, `## Cons`

## Output

Return the fixed strategy document (same format as input, with all issues resolved).

Do NOT add new issues. Do NOT change the fundamental approach. Only fix what was flagged.
