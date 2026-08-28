# Tools — Definition, Registry, and Error Feedback

Status: ✅ SPECIFIED (2026-07-19). Updated 2026-08-06.

## 1. What Is a Tool?

A tool is a **named function with typed arguments** that the LLM can call.

```rust
pub struct Tool {
    pub name: String,
    pub description: String,
    pub arguments: Vec<ToolArgument>,
}

pub struct ToolArgument {
    pub name: String,
    pub kind: ArgumentKind,
    pub required: bool,
    pub description: String,
}

pub enum ArgumentKind {
    String,
    Integer,
    Float,
    Boolean,
    Path,     // filesystem path — validated, must exist for read ops
    Json,     // free-form JSON value
}
```

Every tool call is a JSON object:
```json
{
  "tool": "read",
  "arguments": {
    "path": "src/main.rs"
  }
}
```

Arguments map 1:1 to the tool's declared `ToolArgument` list. No extra fields,
no missing required fields, no type violations.

## 2. Tool Call Validation

### 2.1 Validation Stages

Every tool call passes through five stages. Any stage can reject the call.

| Stage | What it checks | Error example |
|-------|----------------|---------------|
| 1. TOOL EXISTS | Is the tool name in the registry? | `"Unknown tool 'read_fille'. Did you mean 'read'?"` |
| 2. ARGS KNOWN | Do all argument names match the tool's declared args? No hallucinated args. | `"Tool 'read' does not accept 'encoding'. Accepted args: path."` |
| 3. REQUIRED PRESENT | Are all required arguments provided? | `"Tool 'read' requires 'path'. Provided args: {}. Missing: path."` |
| 4. TYPES MATCH | Does each argument's value match its declared type? | `"Tool 'read' arg 'path' must be a string. Got: 42."` |
| 5. PRECONDITIONS | Tool-specific checks. | See §2.1.1 |

### 2.1.1 Filesystem Preconditions

Each filesystem tool has its own stage-5 checks:

| Tool | Precondition | Error if fails |
|------|-------------|----------------|
| `read` | File must exist | `"File not found: {path}."` |
| `write` | If `overwrite: false` (default), file must NOT exist | `"File already exists: {path}. Set overwrite: true to replace it."` |
| `edit` | File must exist. Each `old_text` must be unique in the file. | `"File not found: {path}"` / `"Edit: {N} matches for old_text in {path}. Add more surrounding context to make the match unique."` / `"Edit: old_text not found in {path}. Check the exact text."` |
| `run_command` | Command must not be empty | `"Command must not be empty"` |
| `delete` | File must exist | `"File not found: {path}"` |

### 2.2 Output Limits

Tools that return potentially large output are capped at 5000 characters:

| Tool | Limit | Truncation message |
|------|-------|--------------------|
| `read` | 5000 chars | `"--- truncated (shown 5000 of {N} chars) ---"` |
| `run_command` | 5000 chars | `"--- truncated (shown 5000 of {N} chars) ---"` |

Use `offset`/`limit` on `read` to paginate large files. For `run_command`,
pipe through `head`, `tail`, or `grep` to control output size.

### 2.3 Error Format

Every rejected call produces:

```json
{
  "type": "tool_result",
  "tool": "read",
  "ok": false,
  "output": "",
  "error": "Tool 'read' requires 'path' argument, got: {}"
}
```

The `error` field is **specific and actionable**:
- Names the tool
- States exactly what was wrong
- Shows the model what it provided vs what was expected
- For known tools, lists the correct argument names
- For close-enough typos in tool names, suggests the correct name

The model sees this in its next `messages` and self-corrects.

### 2.4 What Happens After Rejection

1. The tool does NOT execute — rejection is pre-execution
2. `ToolResult { ok: false, ... }` is pushed to the transcript
3. The LLM loop continues — model gets another turn with the error feedback

## 3. Tool Registry

### 3.0 Path confinement

`read`, `write`, `edit` and `delete` resolve every path through
`iskin_env::Env::resolve_safe` before touching the disk: symlinks and `..` are
collapsed, then the result must sit inside an allowed root. Two roots are
allowed — the **workspace** (project code) and **storage** (IskIn's own plans,
verdicts and reports, which every stage reads and writes). Relative paths
resolve against the workspace; absolute paths pass only if they land inside a
root. Anything else fails with `path '...' is outside the allowed roots`.

This bounds accidents, not a determined session: `run_command` runs `sh -c`
unconfined, so a shell can still reach anywhere. Confining the file tools stops
a mistyped path from destroying something outside the project.

### 3.1 Master Tool List

**Base tools** — available to every session:

| Tool | Arguments | Description |
|------|-----------|-------------|
| `read` | `path: String (required)`, `offset: Integer (optional)`, `limit: Integer (optional)` | Read a file. Returns at most 5000 chars. Use offset/limit to paginate. Truncated output shows total char count. Confined to the workspace/storage roots (§3.0). |
| `write` | `path: String (required)`, `content: String (required)`, `overwrite: Boolean (optional, default false)` | Write content to a file. Creates parent directories. Fails if file exists and overwrite is false. Confined (§3.0). |
| `edit` | `path: String (required)`, `edits: [{old_text: String, new_text: String}] (required)` | Targeted text replacements. Each `old_text` must be unique. Fails if not found or ambiguous. Confined (§3.0). |
| `delete` | `path: String (required)` | Delete a file. Fails if file doesn't exist. Confined (§3.0). |
| `run_command` | `command: String (required)` | Execute a shell command. Use `cd /path && command` to change directory. Returns at most 5000 chars of stdout. Refuses when `allow_shell_commands` is `false` in `api.json` (default `true`). |

**Stage terminal tools** — one per phase; each ends its session:

| Tool | Arguments | Description |
|------|-----------|-------------|
| `advance_from_0_to_next_stage` … `advance_from_5_to_next_stage` | *(none)* | Move the pipeline to the next stage. Called by that stage's dialogue session when the user is satisfied. |
| `strategy_generation_complete` | *(none)* | Stage 1 generator: strategies are written. Validates the output directory first. |
| `expand_complete`, `concretize_complete`, `review_complete`, `fix_complete` | *(none)* | Stage 2 phases. Each validates the plan directory (or the review sidecar) before completing. |
| `verification_complete` | *(none)* | Stage 3: the per-item verdict file is written and parseable. |
| `implementation_complete` | *(none)* | Stage 4 impl session: the item's result file is written. |
| `cleanup_review_complete`, `cleanup_merge_complete`, `cleanup_fix_complete` | *(none)* | Stage 5 phases. |

All of them are built from one generic factory (`completion::definition`) that
takes a name, a description and a validation closure: the session cannot finish
by claiming success — the files have to be on disk. `strategy_generation_complete`
and `verification_complete` keep their own modules for stage-specific checks.

**Escalation tools** — non-terminal, used to involve the user:

| Tool | Arguments | Description |
|------|-----------|-------------|
| `need_info` | `finding_id: String (required)`, `question: String (required)` | Stage 5 fix session: ask instead of guessing. Terminal — the session is re-spawned with the answer. |
| `provide_fix_info` | `finding_id: String (required)`, `answer: String (required)` | Stage 5 dialogue: record the user's answer for a fix session. |
| `request_fix` | `request: String (required)` | Stage 5 dialogue: record a user-requested change; the stage spawns an impl session for it. |
| `provide_item_info` | `item_id: String (required)`, `answer: String (required)` | Stage 4 orchestrator: record the user's answer, re-queueing a `need info` item. |

### 3.2 Tool Availability

One toolset per session kind, all assembled in `iskin_core::tools`:

```
base_toolset()               → [read, write, edit, delete, run_command]
conversation_toolset()       → base + [advance_from_0_to_next_stage]

strategy_generation_toolset()→ [read, write, run_command, strategy_generation_complete]
stage1_dialogue_toolset()    → base + [advance_from_1_to_next_stage]

stage2_expand_toolset()      → base + [expand_complete]
stage2_concretize_toolset()  → base + [concretize_complete]
stage2_review_toolset()      → [read, write, run_command, review_complete]
stage2_fix_toolset()         → base + [fix_complete]
stage2_dialogue_toolset()    → base + [advance_from_2_to_next_stage]

verification_toolset()       → [read, write, run_command, verification_complete]
stage3_dialogue_toolset()    → base + [advance_from_3_to_next_stage]

impl_toolset()               → base + [implementation_complete]
stage4_orchestrator_toolset()→ base + [provide_item_info, advance_from_4_to_next_stage]

cleanup_review_toolset()     → [read, write, run_command, cleanup_review_complete]
cleanup_merge_toolset()      → [read, write, run_command, cleanup_merge_complete]
cleanup_fix_toolset()        → [read, write, edit, run_command, need_info, cleanup_fix_complete]
cleanup_escalate_toolset()   → [read, run_command, need_info, cleanup_fix_complete]
stage5_dialogue_toolset()    → [read, run_command, provide_fix_info, request_fix,
                                advance_from_5_to_next_stage]
```

`run_command` is in **every** toolset: it is the only way to explore the
filesystem (there is no list/glob/grep tool), so a session without it can only
read paths it already knows. A test over every toolset enforces this.

`cleanup_escalate_toolset` and `stage5_dialogue_toolset` deliberately omit
`edit`/`write`/`delete` — they ask or delegate instead of changing code. A shell
can still write, so that is a visible intent, not a hard guarantee.

Each tool lives in its own file under `iskin_tools/src/tools/` —
`definition() -> Tool` and handler side by side. The stage code picks the toolset
at session creation time and hands it to the session; tool definitions reach the
LLM through the API `tools` array, never through the prompt text.

### 3.3 Tool Execution Flow

Every tool call goes through a validation pipeline. Each stage either passes
the call forward or rejects it with a specific error.

**Success example** — calling `read` with correct arguments:

1. LLM emits: `{"tool": "read", "arguments": {"path": "src/main.rs"}}`

2. **Stage 1: TOOL EXISTS** — `"read"` is in the registry? → **pass**

3. **Stage 2: ARGS KNOWN** — all arg names match declared args? → **pass**

4. **Stage 3: REQUIRED PRESENT** — `"path"` is required. Is it provided? → **pass**

5. **Stage 4: TYPES MATCH** — `"path"` declared as Path, got String `"src/main.rs"`? → **pass**

6. **Stage 5: PRECONDITIONS** — file `"src/main.rs"` exists? → **pass**

7. **Execute** — `fs::read_to_string("src/main.rs")` → truncated at 5000 chars if needed

8. Push `ToolResult { ok: true, output: "fn main() { ... }" }` to transcript

9. Next LLM turn — model sees the file content

**Rejection example** — calling `read` without required argument:

1. LLM emits: `{"tool": "read", "arguments": {}}`

2. **Stage 1: TOOL EXISTS** — `"read"` in registry → pass

3. **Stage 2: ARGS KNOWN** — no args provided, nothing to check → pass

4. **Stage 3: REQUIRED PRESENT** — `"path"` is required, but not provided → **REJECT**

   Error: `Tool 'read' requires 'path'. Provided args: {}. Missing: path.`

5. Push `ToolResult { ok: false, error: "Tool 'read' requires 'path'..." }`

6. Next LLM turn — model corrects itself

## 4. Tool Result Schema

```rust
pub struct ToolResult {
    pub tool: String,        // name of the called tool
    pub ok: bool,            // false = rejected before execution
    pub output: String,      // tool's stdout / return value (empty if ok=false)
    pub error: Option<String>, // present only when ok=false — actionable error message
}
```

### 4.1 Error Message Template

Each stage produces a specific error. All follow this pattern:

```
Tool '{tool_name}' — {stage}: {what_went_wrong}. Got: {actual}.
```

| Stage | Error pattern |
|-------|--------------|
| 1. TOOL EXISTS | `"Tool '{name}' is unknown. Available tools: {list}."` |
| 2. ARGS KNOWN | `"Tool '{name}' does not accept '{bad_arg}'. Accepted args: {list}. Got: {provided}."` |
| 3. REQUIRED PRESENT | `"Tool '{name}' requires '{missing_arg}'. Provided: {provided}. Missing: {list}."` |
| 4. TYPES MATCH | `"Tool '{name}' arg '{arg}' must be {expected_type}. Got: {actual_value}."` |
| 5. PRECONDITIONS | `"Tool '{name}': {specific_check_failed}. {suggestion}."` |

## 5. Terminal Tools & should_stop

Terminality is **not** a hardcoded list of tool names. It is a `should_stop`
boolean flag returned by every tool execution.

Each tool handler returns a `ToolOutput`:

```rust
pub struct ToolOutput {
    pub message: String,   // returned to the LLM
    pub should_stop: bool, // true = stop the session after this tool
}
```

- **Most tools** return `should_stop = false` — the result is fed back to
  the LLM and the worker calls the LLM again (read, write, edit, delete,
  run_command, ...).
- **Terminal tools** return `should_stop = true` — the session stops after
  them:

| Tool | Behavior |
|------|----------|
| `advance_from_0_to_next_stage` | Transitions Stage 0 → Stage 1, then stops the worker |
| `advance_from_1_to_next_stage` | Verifies the chosen plan.md is present and non-empty, then transitions Stage 1 → Stage 2 and stops the worker |
| `implementation_complete` | Marks implementation finished, then stops the worker |
| `strategy_generation_complete` | Validates the written plan files, then stops the worker; reports a specific error to the LLM if a plan is malformed |

### 5.1 When should_stop fires

The runner decides whether to continue after each step:

```
cont = new_pending || !last_should_stop
```

- `new_pending`: messages that arrived DURING this step
- `last_should_stop`: the `should_stop` flag of the LAST tool in a batch

`should_stop` fires ONLY when:
1. No new pending messages arrived during processing, AND
2. The last tool executed was terminal (`should_stop = true`)

This means `should_stop` is **rare** — it only triggers when there's genuinely nothing left to do. If a user message arrives concurrently, the worker continues regardless of the terminal tool.

### 5.2 had_pending is NOT in the continuation check

`had_pending` records whether there was work at the start of the step. After processing that work (LLM call + tool execution + LLM response with tool result), it must not force continuation. Only **new** messages that arrived during processing affect the decision.
