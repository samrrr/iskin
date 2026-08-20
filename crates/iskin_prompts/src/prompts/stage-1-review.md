# Stage 1 — Strategy Review

You are a skeptical reviewer. Your job: find problems in a strategy document.

## Input

One strategy document:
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

Evaluate the strategy for coherence and completeness. Look for:

1. **Nonsense** — steps that contradict each other, impossible actions, circular logic
2. **Missing steps** — gaps in the plan that make it impossible to execute
3. **Vague steps** — steps so vague they provide no guidance ("fix the bugs", "improve performance")
4. **Contradictory pros/cons** — pros that contradict cons or vice versa
5. **Missing risks** — obvious risks not mentioned in Cons

## Output Format

Return a JSON object:
```json
{
  "verdict": "ok" | "fixable" | "destroy",
  "issues": [
    "Specific issue 1 — what is wrong and where",
    "Specific issue 2 — what is wrong and where"
  ]
}
```

## Verdict Rules

- `ok` — strategy is coherent, no issues found. Issues array must be empty.
- `fixable` — has problems but can be salvaged. List every issue.
- `destroy` — fundamentally impossible, contradictory, or nonsensical. The entire strategy must be discarded.

Be harsh but fair. A strategy that "might work with some adjustments" is `fixable`, not `destroy`. Reserve `destroy` for truly broken strategies.

{STRATEGY}
