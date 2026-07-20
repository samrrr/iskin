# Plan Model — What a Plan Is in IskIn

Status: ✅ IMPLEMENTED (M2.4 plan graph model, f8f95f1, 2026-07-17).
Supersedes: `Plan`/`PlanStep`/`StepResult` from M2.1 (`iskin_types::stream`) — flat step list with `parallelizable: bool` is the wrong model.

## Place in the Architecture

IskIn's memory has two primary stores: **Facts** (world model) and **Plans**.
A plan is a data structure owned by the system — not text inside a prompt.

## Structure

- A plan is a **directed graph** of items with nesting levels.
- Two node kinds:
  - **Leaf** — atomic item, the only carrier of executable content.
  - **Group** — union of its children, has no content of its own.
- A parent IS the union of its children. Group status is derived: all children done → group done.
- **Edges** are directed and express ordering/dependency ("A before B").
  Edges live inside a group and connect only that group's children.
- No edge between two nodes → they are independent → candidates for parallel implementation sessions.

## Complexity Gradation

1. Simplest plan — **a single leaf**.
2. Next — **one group containing a chain of leaves** executed one after another.
3. Beyond that — multiple groups, branching, nested expansions.

## Decomposition — Lazy, at Execution Time

- Upon reaching a leaf, **the LLM itself decides**: execute as-is, or expand it into a subgraph.
  No granularity heuristics in code — the judgment about granularity belongs to the LLM.
- An expanded leaf becomes a group **under the same id** (existing edges stay valid; the leaf's goal becomes the group's title).
- A subgraph is structured exactly like the whole plan — the recursion is uniform;
  the executor does not distinguish "plan" from "subplan".

## Hard Limits (IskIn config, not LLM discretion)

- **Depth: 5** levels. At the bottom, no further decomposition is allowed —
  the leaf must execute or honestly fail.
- **Width: 10** items per level. If the LLM produces more, the system calls the LLM
  again: "group these" — split into smaller groups by adding an intermediate level.
  Content does not change, only organization.
- The graph validator is deterministic code, run after every expansion.

## Types (sketch for `iskin_types::plan`)

```rust
Plan       { id, goal, root, nodes: HashMap<PlanNodeId, PlanNode>, timestamps }
PlanNode   = Leaf(PlanLeaf) | Group(PlanGroup)
PlanLeaf   { id, goal, entities: Vec<EntityId> /* P25 */, status, result: Option<LeafResult> }
LeafStatus = Pending | Running | Done | Failed
LeafResult { summary, produced_facts: Vec<FactId> }
PlanGroup  { id, title, children /* ≤10 */, edges: Vec<PlanEdge> }
PlanEdge   { from, to }   // `from` completes before `to` starts
```

- `Limits`: `max_group_children = 10`, `max_plan_depth = 5`.
- Derived things are NOT stored: group status, leaf readiness (all predecessors done),
  depth — all computed.

## Escalation (decided 2026-07-17)

- **Leaf failure → escalate to Session.** No automatic policy for successors in code;
  Session receives the failure and decides (replan the group, drop successors, ask the user).
- **Destructive plan detected → Session shows plan summary to user for confirmation.**
  Not an escalation, not a failure — a mandatory gate. Session MUST confirm understanding
  before spawning any implementation session that carries destructive actions. See "Destructive Action
  Confirmation" below.
  Session receives the failure and decides (replan the group, drop successors, ask the user).
- **Insufficient data or unclear what to do → escalate to Session.** An implementation session does not
  improvise or guess past ambiguity — anything it cannot resolve goes up.
- Implication for types: escalation is a distinct leaf outcome, not just `Failed`.
  The leaf can fail (tried and broke) or escalate (needs a decision/data). Sketch:
  `LeafStatus = Pending | Running | Done | Failed | Escalated { question }` — exact shape TBD.

## Leaf Termination & Verification (decided 2026-07-17)

An implementation session working a leaf has exactly **three exit paths**:

1. **Success** — done, self-report in `LeafResult.summary`. Terminal.
2. **Error** — tried and failed (`Failed`). Terminal.
3. **No data / unclear** — escalation to Session. **NOT terminal**: escalation does not
   end the implementation session's session. The stream is **suspended** — context preserved —
   until new data arrives (from Session / the user), then it resumes where it stopped.

Status flow: `Escalated → (new data) → Running`. Terminal statuses are only `Done` and `Failed`.

`LeafResult.summary` is the LLM's self-report — whatever the LLM wrote, it wrote.
No machine-checkable done-criterion at the leaf level; the plan layer does not verify
reports. Catching false "success" is not the plan's job (Tribunal territory, M3).

## Destructive Action Confirmation (decided 2026-07-17)

Any action that mutates outside the workspace boundary requires explicit user confirmation.

**Classification — three tiers:**

| Tier | Examples | Confirmation |
|---|---|---|
| **Safe** | ReadFile, ListDirectory, ListProcesses | Never ask |
| **Destructive-local** | WriteFile (inside workspace), DeleteFile (single file, inside workspace), MoveToTrash (single item) | Plan-level only — Session shows summary |
| **Destructive-suspicious** | RunCommand, DeleteFile (recursive/glob), WriteFile (outside workspace), HttpPost, SendEmail, MoveToTrash (bulk) | Plan-level + per-Action confirmation |

**Suspicious triggers:**
- Recursive/bulk operations (glob `*`, `-r`, `--recursive`, `foreach`)
- Actions outside workspace boundary
- Shell commands (always suspicious — command may do anything)
- Network actions (HTTP, email)
- File ops affecting >10 items at once

**Simple rule:** single file inside workspace → no action-level nag.
"Remove one folder to trash" — plan summary shows it, but doesn't ask per-action.
"Delete all `.rs` files recursively" — plan summary + confirm each bulk operation.

**Flow:**
```text
implementation session: "Next action is RunCommand('del /s /q project/')"
  → Tools: check action classification → DESTRUCTIVE
  → Tools does NOT execute. Returns ActionResult::ConfirmationRequired { action, reason }
  → Impl suspends, escalates to Session: "I need to do X. Confirm?"
  → Session → Conversation → User: "IskIn wants to run: del /s /q project/. Allow?"
  → User: "yes" or "no"
  → Session → Impl → Tools: execute (or cancel)
```

**Types sketch:**
```rust
ActionResult = CommandRun { .. } | FileWritten { .. } | ... | ConfirmationRequired { action: Action, reason: String }
```

**Two-level confirmation:**

1. **Plan-level** — main session, BEFORE spawning any Impl:
   Session receives a plan containing destructive actions → shows the plan summary to the user:
   *"I understood your order as: delete X, Y, Z. Proceed?"*
   This is about UNDERSTANDING, not execution. Does Session correctly understand the user's intent?

2. **Action-level** — Tools, BEFORE executing each destructive action:
   *"About to run: del /s /q C:\\project. Confirm?"*
   This is about EXECUTION — the last gate before the shell.

**Rule:** confirmation is per-action at the Tools level. A plan with 5 destructive steps
may get plan-level approval once, then action-level confirmation for each step.
Future optimization: "approve all actions in this plan".

**User direct commands vs LLM-generated actions — no difference.**
The gate doesn't care who originated the action. Destructive is destructive.
Confirmation is required regardless of source.

## Open Questions

- Replan mechanics: who rewrites the graph when a group is unrecoverable — main session
  regenerates the subgraph under the same group id?
- Plan persistence: JSON on disk alongside the fact store (D3), same versioning rules?
