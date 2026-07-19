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
  "tool": "read_file",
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
| 1. TOOL EXISTS | Is the tool name in the registry? | `"Unknown tool 'read_fille'. Did you mean 'read_file'?"` |
| 2. ARGS KNOWN | Do all argument names match the tool's declared args? No hallucinated args. | `"Tool 'read_file' does not accept 'encoding'. Accepted args: path."` |
| 3. REQUIRED PRESENT | Are all required arguments provided? | `"Tool 'read_file' requires 'path'. Provided args: {}. Missing: path."` |
| 4. TYPES MATCH | Does each argument's value match its declared type? | `"Tool 'read_file' arg 'path' must be a string. Got: 42."` |
| 5. PRECONDITIONS | Tool-specific checks (e.g. file exists for read, not overwriting for write). | `"File not found: src/mian.rs. Did you mean 'src/main.rs'?"` |

### 2.2 Error Format

Every rejected call produces:

```json
{
  "type": "tool_result",
  "tool": "read_file",
  "ok": false,
  "output": "",
  "error": "Tool 'read_file' requires 'path' argument, got: {}"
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

Every tool that exists in the system. Arguments are listed with their types.

| Tool | Arguments | Description |
|------|-----------|-------------|
| `report_to_main` | `kind` or `status: String (required)`, `text: String (required)` | Send a report to the main session. Variants depend on who calls it: conversation session uses `kind` (`"new_task"` / `"modify_current"`), implementation session uses `status` (`"solved"` / `"need_info"` / `"failed"`). |
| `send_message` | `target: String (required)`, `text: String (required)` | Send a message to a target. `target` = `"user"` (routes to conversation session → user) or a session_id (sends to a specific implementation session). MAIN SESSION ONLY. |
| `create_plan` | `goal: String (required)` | Create a plan from an intent. MAIN SESSION ONLY. |
| `spawn_impl` | `goal: String (required)`, `files: Vec<String> (optional)` | Spawn an implementation session. MAIN SESSION ONLY. |
| `sleep` | — | Go Passive, wait for implementation sessions to report. MAIN SESSION ONLY. |
| `read_file` | `path: Path (required)` | Read a file from disk. IMPL SESSION ONLY. |
| `write_file` | `path: Path (required)`, `content: String (required)` | Write a file to disk. IMPL SESSION ONLY. |
| `run_command` | `command: String (required)`, `cwd: Path (optional)` | Execute a shell command. IMPL SESSION ONLY. |
| `delete_file` | `path: Path (required)` | Delete a file (moves to trash). IMPL SESSION ONLY. |

### 3.2 Tool Availability Matrix

Which sessions can call which tools.

| Tool | Conversation | Main | Impl |
|------|:---:|:---:|:---:|
| `report_to_main` | ✅ | ❌ | ✅ |
| `send_message` | ❌ | ✅ | ❌ |
| `create_plan` | ❌ | ✅ | ❌ |
| `spawn_impl` | ❌ | ✅ | ❌ |
| `sleep` | ❌ | ✅ | ❌ |
| `read_file` | ❌ | ❌ | ✅ |
| `write_file` | ❌ | ❌ | ✅ |
| `run_command` | ❌ | ❌ | ✅ |
| `delete_file` | ❌ | ❌ | ✅ |

Rules:

- **Conversation** — one tool: `report_to_main`. Classifies user intent, forwards to main session. Never touches filesystem, never talks to user directly.
- **Main** — manages plans and delegation. `send_message` to user or Impl sessions. Never touches filesystem.
- **Impl** — executes concrete work. Filesystem tools + `report_to_main` for termination (three statuses). Never talks to user or other Impl sessions.

### 3.3 Tool Execution Flow

Every tool call goes through a validation pipeline. Each stage either passes the call
forward or rejects it with a specific error.

```
LLM emits:  {"tool": "read_file", "arguments": {"path": "src/main.rs"}}
    │
    ▼
┌─ Stage 1: TOOL EXISTS ─────────────────────────────────────────┐
│ "read_file" in registry?                                yes ✓  │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 2: ARGS KNOWN ──────────────────────────────────────────┐
│ All argument names match declared args?                 yes ✓  │
│ (no hallucinated/unknown args)                                 │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 3: REQUIRED PRESENT ────────────────────────────────────┐
│ "path" is required — is it provided?                   yes ✓  │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 4: TYPES MATCH ─────────────────────────────────────────┐
│ "path" declared as Path — got String "src/main.rs"?    yes ✓  │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 5: PRECONDITIONS ───────────────────────────────────────┐
│ Tool-specific: file "src/main.rs" exists?              yes ✓  │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Execute ──────────────────────────────────────────────────────┐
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
LLM emits:  {"tool": "read_file", "arguments": {}}
    │
    ▼
┌─ Stage 1: TOOL EXISTS ───────────────── pass ──────────────────┐
│ "read_file" in registry — yes                                  │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 2: ARGS KNOWN ────────────────── pass ──────────────────┐
│ (no args provided — nothing to check)                          │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
┌─ Stage 3: REQUIRED PRESENT ─────────── REJECT ─────────────────┐
│ "path" is required, but not provided                           │
│                                                                │
│ Error: "Tool 'read_file' requires 'path'.                      │
│         Provided args: {}. Missing: path."                     │
└────────────────────────────────────────────────────────────────┘
    │
    ▼
Push ToolResult { ok: false, error: "Tool 'read_file' requires ..." }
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
