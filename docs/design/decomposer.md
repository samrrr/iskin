# Decomposer — Two-Stage Intent Understanding

Stage 1: ASSESS the user message against concrete criteria.
Stage 2: DECIDE — clarify the intent, or forward to Session for planning.

## Stage 1 — Assessment (LLM call)

The system prompt presents the full conversation history and asks the LLM
to rate the latest user message on these axes:

| # | Axis | What it measures | Gradation |
|---|------|-----------------|-----------|
| 1 | Clarity | Is the intent expressed unambiguously? | none, low, medium, high |
| 2 | Completeness | Are all necessary details present (files, paths, constraints)? | none, low, medium, high |
| 3 | Correctness | Are there factual errors in the message? | none, low, medium, high |
| 4 | Consistency | Does this message conflict with previous ones? | none, low, medium, high |
| 5 | Actionability | Can a concrete plan be built from this? | none, low, medium, high |

Each axis gets a rating (none/low/medium/high) and an optional comment.

Output JSON:
```json
{
  "assessment": {
    "clarity":       { "level": "low",   "comment": "missing file name" },
    "completeness":  { "level": "medium", "comment": "goal is clear but file path unspecified" },
    "correctness":   { "level": "none",  "comment": null },
    "consistency":   { "level": "none",  "comment": null },
    "actionability": { "level": "low",   "comment": "cannot build steps without knowing which crate" }
  },
  "overall": "unclear",
  "restated_goal": "Fix the build error in the project"
}
```

`overall`: "clear" | "unclear"

## Stage 2 — Decision (code, no LLM)

Rust code reads the assessment JSON and applies deterministic rules:

- If `overall == "unclear"` OR any axis has level `"high"` → CLARIFY
- Otherwise → FORWARD to Session

### Clarify path
- Call LLM with a clarification prompt: "The user said: {message}.
  The following is unclear: {unclear_axes}. Ask ONE specific question
  to resolve the ambiguity."
- Return the question to the user via conversation session.
- Do NOT forward to Session.

### Forward path
- Build a `DecomposedIntent`:
  - `goal`: `restated_goal` from assessment
  - `constraints`: extracted from assessment comments
  - `entities`: empty (M2.6 — entity extraction later)
  - `clarification_needed`: `None`
- Forward to main session as IntentRequest.

## Conversation history

The assessment LLM receives:
- System prompt describing the assessment task
- Full conversation history (user messages + agent responses)
- Latest user message marked as "CURRENT MESSAGE: ..."

This context allows the LLM to detect:
- Contradictions ("I said create, now you're saying delete")
- Time patterns (multiple rapid messages = frustration/urgency)
- Missing context from earlier messages

## Implementation notes

- Two LLM calls per user message (assessment + optional clarification)
- Assessment is cached: if the user sends a follow-up before agent responds,
  only re-assess the new message
- Decision is deterministic Rust code — no LLM judgment in Stage 2
- Backward compatible: old `IntentDecomposer` remains available; `OrchestratorComponents`
  accepts `two_stage_decomposer: Option<TwoStageDecomposer>` — when set, it takes
  precedence over `intent_decomposer`
