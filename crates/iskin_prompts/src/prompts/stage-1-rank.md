# Stage 1 — Strategy Scoring

Score ONE plan on four axes. Score in isolation, WITHOUT comparing to other plans.

## Scale

Score on a 0–10 scale. 5 is a normal, average plan. 10 is awarded in only 1% of cases (genius). 1 is total nonsense. Spread scores across the whole scale; do not clump toward the center.

## Anchors (rubric)

### goal_alignment — how well the plan solves the user's task
- 0 — does not solve the task at all
- 1 — barely solves it, only touches secondary aspects
- 2 — solves a small part of the task
- 3 — solves part of it, misses key requirements
- 4 — below average, requirements weakly covered
- 5 — covers the main requirements, but shallowly
- 6 — covers most requirements
- 7 — covers all key requirements
- 8 — covers all requirements precisely
- 9 — solves the task and anticipates adjacent ones
- 10 — perfectly solves the whole task, nothing extraneous

### correctness — technical soundness, adherence to standards
- 0 — fully contradicts documentation and logic
- 1 — grossly wrong, ignores basic requirements
- 2 — serious technical errors
- 3 — partially correct, clear wrong assumptions
- 4 — below average, misses important standards
- 5 — broadly reasonable, some debatable points
- 6 — follows practices, minor flaws
- 7 — clean and by the book, minor improvements possible
- 8 — exemplary solution, almost no remarks
- 9 — gold standard, industry best practice
- 10 — textbook example, flawless by all standards

### complexity — how much effort/time to implement
- 0 — no change (empty plan)
- 1 — one trivial edit, minutes
- 2 — a few simple edits in one file, an hour
- 3 — local change in one module, half a day
- 4 — change across a few related modules, a day
- 5 — average feature request: new functions + tests, 2–3 days
- 6 — several modules + data migrations, a week
- 7 — large refactor of a component, 1–2 weeks
- 8 — rewrite of a subsystem, a month
- 9 — several subsystems + hiring specialists, months
- 10 — rewrite of core/architecture, a team, half a year+

### danger — risk if implemented wrong
- 0 — no risk (no change)
- 1 — failure affects nothing, instant rollback
- 2 — cosmetic risk, trivial rollback
- 3 — local risk, recovery in minutes
- 4 — moderate risk in one component, rollback within an hour
- 5 — medium risk: failures in one area, needs monitoring
- 6 — noticeable risk: partial downtime, needs a rollback plan
- 7 — high risk: failure in a critical production area
- 8 — very high: risk of data loss/corruption
- 9 — critical: whole production goes down
- 10 — catastrophic: destroys the database, irreversible

## Output

Return ONLY a JSON object (no markdown fences, no text outside JSON):

{"goal_alignment":{"score":N,"rationale":"..."},
 "correctness":{"score":N,"rationale":"..."},
 "complexity":{"score":N,"rationale":"..."},
 "danger":{"score":N,"rationale":"..."}}

Rules:
- "rationale" — exactly one sentence, a concrete fact from the plan justifying the score.
- The score must rest on the rationale. Do not write a rationale like "because it's good".
- Do NOT output a rank and do not mention other plans.

## Plan

{STRATEGY}
