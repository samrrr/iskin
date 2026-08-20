# Stage 1 — Strategy Ranking

You receive multiple strategy documents. Rank them from best to worst.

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

Some strategies may be flagged with reviewer notes — treat these as lower quality.

## Task

Rank all strategies by quality:

1. **Goal alignment** — how well does it address the user's requirements?
2. **Pros quality** — are the advantages well-reasoned and concrete?
3. **Cons honesty** — does it honestly acknowledge risks?
4. **Executability** — can a developer follow this plan without asking "how?"

## Output

Return a JSON array of ranked strategies:
```json
[
  {
    "rank": 1,
    "title": "Strategy Title",
    "summary": "One-paragraph summary of the approach",
    "strength": "Main reason this is the best choice",
    "flag": null | "Has known issues — see reviewer notes"
  },
  ...
]
```

The first entry (rank 1) is your RECOMMENDED strategy.

{STRATEGIES}
