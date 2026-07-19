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
| `delete` | File must exist | `"File not found: {path}"` |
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
| `report_to_main` | `kind` or `status: String (required)`, `text: String (required)` | Send a report to the main session. Conversation: `kind` = `"new_task"` / `"modify_current"`. Impl: `status` = `"solved"` / `"need_info"` / `"failed"`. |
| `send_message` | `target: String (required)`, `text: String (required)` | Send a message. `target` = `"user"` or a session_id. MAIN SESSION ONLY. |
| `create_plan` | `goal: String (required)` | Create a plan from an intent. MAIN SESSION ONLY. |
| `spawn_impl` | `goal: String (required)`, `files: Vec<String> (optional)` | Spawn an implementation session. MAIN SESSION ONLY. |
| `sleep` | `seconds: Integer (required)` | Pause execution. Range: 1–300. If >300 → clamped to 300, result reports actual duration. If ≤0 → tool error. MAIN SESSION ONLY. |
| `read` | `path: Path (required)`, `offset: Integer (optional)`, `limit: Integer (optional)` | Read a file. Without offset/limit — whole file (truncated at limit). With offset — starts at line N. With limit — max N lines. IMPL SESSION ONLY. |
| `write` | `path: Path (required)`, `content: String (required)`, `overwrite: Boolean (optional, default false)` | Write a file. By default, fails if file exists. Set `overwrite: true` to explicitly allow overwriting. IMPL SESSION ONLY. |
| `edit` | `path: Path (required)`, `edits: [{old_text: String, new_text: String}] (required)` | Targeted text replacements in an existing file. Each `old_text` must be unique in the file. For large files — avoids rewriting the whole thing. Fails if file doesn't exist. IMPL SESSION ONLY. |
| `run_command` | `command: String (required)`, `cwd: Path (optional)` | Execute a shell command. IMPL SESSION ONLY. |
| `delete` | `path: Path (required)` | Delete a file (moves to trash). Fails if file doesn't exist. IMPL SESSION ONLY. |

### 3.2 Tool Availability Matrix

| Tool | Conversation | Main | Impl |
|------|:---:|:---:|:---:|
| `report_to_main` | ✅ | ❌ | ✅ |
| `send_message` | ❌ | ✅ | ❌ |
| `create_plan` | ❌ | ✅ | ❌ |
| `spawn_impl` | ❌ | ✅ | ❌ |
| `sleep` | ❌ | ✅ | ❌ |
| `read` | ❌ | ❌ | ✅ |
| `write` | ❌ | ❌ | ✅ |
| `edit` | ❌ | ❌ | ✅ |
| `run_command` | ❌ | ❌ | ✅ |
| `delete` | ❌ | ❌ | ✅ |

Rules:

- **Conversation** — one tool: `report_to_main`. Classifies user intent, forwards to main session. Never touches filesystem.
- **Main** — manages plans and delegation. `send_message` to user or Impl sessions. Never touches filesystem.
- **Impl** — executes concrete work. Filesystem tools + `report_to_main` for termination. Never talks to user or other Impl sessions.

### 3.3 Tool Execution Flow

Every tool call goes through a validation pipeline. Each stage either passes the call
forward or rejects it with a specific error.

```
LLM emits:  {"tool": "read", "arguments": {"path": "src/main.rs"}}
    │
    ▼
┌─ Stage 1: TOOL EXISTS ─────────────────────────────────────────┐
│ "read" in registry? yes ✓                                      │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 2: ARGS KNOWN ──────────────────────────────────────────┐
│ All argument names match declared args? yes ✓                  │
│ (no hallucinated/unknown args)                                 │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 3: REQUIRED PRESENT ────────────────────────────────────┐
│ "path" is required — is it provided? yes ✓                     │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 4: TYPES MATCH ─────────────────────────────────────────┐
│ "path" declared as Path — got String "src/main.rs"? yes ✓      │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 5: PRECONDITIONS ───────────────────────────────────────┐
│ File "src/main.rs" exists? yes ✓                               │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage EXECUTE ────────────────────────────────────────────────┐
│ fs::read_to_string("src/main.rs")                              │
│ → Ok("fn main() { ... }")                                      │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
Push ToolResult { ok: true, output: "fn main() { ... }" }
    │
    ▼
Next LLM turn
```

#### Rejection Flow

Each stage produces a specific, actionable error:

```
LLM emits:  {"tool": "read", "arguments": {}}
    │
    ▼
┌─ Stage 1: TOOL EXISTS ─ pass───────────────────────────────────┐
│ "read" in registry — yes                                       │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 2: ARGS KNOWN ─ pass────────────────────────────────────┐
│ (no args provided — nothing to check)                          │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 3: REQUIRED PRESENT ─ REJECT────────────────────────────┐
│ "path" is required, but not provided                           │
│                                                                │
│ Error: "Tool 'read' requires 'path'.                           │
│ Provided args: {}. Missing: path."                             │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
Push ToolResult { ok: false, error: "Tool 'read' requires ..." }
    │
    ▼
Next LLM turn — model corrects: {"path": "src/main.rs"}
```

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
