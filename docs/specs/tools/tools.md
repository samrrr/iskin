# Tools — Definition, Registry, and Error Feedback

Status: ✅ SPECIFIED (2026-07-19).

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
| `read` | File must exist | `"File not found: {path}. Did you mean '{suggestion}'?"` |
| `write` | If `overwrite: false` (default), file must NOT exist | `"File already exists: {path}. Set overwrite: true to replace it."` |
| `edit` | File must exist. Each `old_text` must be unique in the file. | `"File not found: {path}"` / `"Edit: old_text '{...}' is not unique in {path}"` |
| `run_command` | Command must not be empty | `"Command must not be empty"` |
| `sleep` | `seconds` must be ≥ 1 | `"Sleep requires seconds ≥ 1. Got: 0."` |

**`sleep` clamping**: if `seconds > 300`, the tool succeeds but sleeps exactly 300s
and reports `"slept for 300 seconds (requested {N}, clamped to max 300)"`. This is
NOT an error — the tool succeeds, just with a clamped duration. Only `seconds ≤ 0` is a rejection.

### 2.2 Error Format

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

### 2.3 What Happens After Rejection

1. The tool does NOT execute — rejection is pre-execution
2. `ToolResult { ok: false, ... }` is pushed to the transcript
3. The LLM loop continues — model gets another turn with the error feedback
4. No step counter increment? (open: should a rejected call count as a step?)

## 3. Tool Registry

### 3.1 Master Tool List

| Tool | Arguments | Description |
|------|-----------|-------------|
| `report_to_main` | `status: String (required)`, `text: String (required)` | Send a report to the orchestrator session. `status` = `"solved"`, `"failed"`, or `"need_info"`. |
| `send_message` | `target: String (required)`, `text: String (required)` | Send a message. `target` = `"user"` or a session_id. |
| `spawn_impl` | `item_id: String (required)`, `item_file: Path (required)`, `context_files: Vec<Path> (optional)` | Spawn an implementation session for a plan item. Injects the item file as pinned context. |
| `sleep` | `seconds: Integer (required)` | Pause execution. Range: 1–300. If >300 → clamped to 300, result reports actual duration. If ≤0 → tool error. |
| `read` | `path: Path (required)`, `offset: Integer (optional)`, `limit: Integer (optional)` | Read a file. Without offset/limit — whole file (truncated at limit). With offset — starts at line N. With limit — max N lines. |
| `write` | `path: Path (required)`, `content: String (required)`, `overwrite: Boolean (optional, default false)` | Write a file. By default, fails if file exists. Set `overwrite: true` to explicitly allow overwriting. |
| `edit` | `path: Path (required)`, `edits: [{old_text: String, new_text: String}] (required)` | Targeted text replacements in an existing file. Each `old_text` must be unique in the file. For large files — avoids rewriting the whole thing. Fails if file doesn't exist. |
| `apply_patch` | `input: String (required)` | Apply a unified-format patch to one or more files. Safer and more reliable than `edit` for multi-file or multi-hunk changes. |
| `run_command` | `command: String (required)`, `cwd: Path (optional)` | Execute a shell command. |
| `process` | `action: String (required) = "list" \| "poll" \| "log" \| "kill"`, `session_id: String (optional)`, `timeout: Integer (optional)` | Manage background commands started by `run_command`. `list` — show all running. `poll` — wait for completion. `log` — read output. `kill` — terminate. |
| `sessions_list` | *(none)* | List all active sessions in the registry: session_id, kind, status (is_running). Returns JSON array. |
| `advance_to_next_stage` | *(none)* | Trigger stage transition (0→1, 4→5). Only available in stages where the session decides when to advance. |

### 3.2 Tool Availability

**Basic file and command tools are available to every session:**
`read`, `write`, `edit`, `run_command`.

**Special tools are available only to sessions that need them:**
- `advance_to_next_stage` — only for sessions that manage stage transitions
  (Stage 0 dialogue, Stage 4 orchestrator).
- `spawn_impl` / `sleep` / `sessions_list` — only for the orchestrator session.
- `send_message` — only for sessions that have a target to send to
  (e.g., impl session sends to orchestrator, not the other way).
- `process` — only for sessions that spawn background commands (impl sessions).

The stage code sets the tool set at session creation time.
See [`session-structure.md` §4.4](../../concepts/session-structure.md#44-session-startup--system-prompt--tool-injection).

### 3.3 Tool Execution Flow

Every tool call goes through a validation pipeline. Each stage either passes
the call forward or rejects it with a specific error.

**Success example** — calling `read` with correct arguments:

1. LLM emits: `{"tool": "read", "arguments": {"path": "src/main.rs"}}`

2. **Stage 1: TOOL EXISTS** — `"read"` is in the registry? → **pass**

3. **Stage 2: ARGS KNOWN** — all arg names match declared args? No hallucinated args? → **pass**

4. **Stage 3: REQUIRED PRESENT** — `"path"` is required. Is it provided? → **pass**

5. **Stage 4: TYPES MATCH** — `"path"` declared as Path, got String `"src/main.rs"`? → **pass**

6. **Stage 5: PRECONDITIONS** — file `"src/main.rs"` exists? → **pass**

7. **Execute** — `fs::read_to_string("src/main.rs")` → `Ok("fn main() { ... }")`

8. Push `ToolResult { ok: true, output: "fn main() { ... }" }` to transcript

9. Next LLM turn — model sees the file content

**Rejection example** — calling `read` without required argument:

1. LLM emits: `{"tool": "read", "arguments": {}}`

2. **Stage 1: TOOL EXISTS** — `"read"` in registry → pass

3. **Stage 2: ARGS KNOWN** — no args provided, nothing to check → pass

4. **Stage 3: REQUIRED PRESENT** — `"path"` is required, but not provided → **REJECT**

   Error: `Tool 'read' requires 'path'. Provided args: {}. Missing: path.`

5. Push `ToolResult { ok: false, error: "Tool 'read' requires 'path'..." }`

6. Next LLM turn — model corrects itself: `{"tool": "read", "arguments": {"path": "src/main.rs"}}`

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
