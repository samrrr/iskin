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

### 2.1 What Gets Checked

| Check | Error message example |
|-------|----------------------|
| Unknown tool name | `"Unknown tool 'read_fille'. Did you mean 'read_file'?"` |
| Missing required argument | `"Tool 'read_file' requires 'path' argument, got: {}"` |
| Extra argument | `"Tool 'read_file' does not accept argument 'encoding'. Accepted arguments: path"` |
| Type mismatch | `"Tool 'read_file' argument 'path' must be String, got: 42"` |
| Path doesn't exist (read ops) | `"File not found: src/mian.rs. Did you mean 'src/main.rs'?"` |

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

```
LLM emits:  {"tool": "read_file", "arguments": {"path": "src/main.rs"}}
    │
    ▼
┌─ Validate ──────────────────────────────────────────┐
│ 1. Tool "read_file" exists in registry?     yes ✓   │
│ 2. Required arg "path" present?             yes ✓   │
│ 3. Extra args?                              no  ✓   │
│ 4. "path" is Path/String?                   yes ✓   │
│ 5. File exists?                             yes ✓   │
└─────────────────────────────────────────────────────┘
    │
    ▼
┌─ Execute ───────────────────────────────────────────┐
│ fs::read_to_string("src/main.rs")                    │
│ → Ok("fn main() { ... }")                           │
└─────────────────────────────────────────────────────┘
    │
    ▼
Push ToolResult { ok: true, output: "fn main() { ... }" } to transcript
    │
    ▼
Next LLM turn — model sees the file content
```

#### Rejection Flow

```
LLM emits:  {"tool": "read_file", "arguments": {}}
    │
    ▼
┌─ Validate ──────────────────────────────────────────┐
│ 2. Required arg "path" present?             NO  ✗   │
└─────────────────────────────────────────────────────┘
    │
    ▼
Push ToolResult {
    ok: false,
    error: "Tool 'read_file' requires 'path' argument, got: {}",
} to transcript
    │
    ▼
Next LLM turn — model sees the error and corrects:
{"tool": "read_file", "arguments": {"path": "src/main.rs"}}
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

Every error follows this pattern:

```
Tool '{tool_name}' {problem}. {expected}. Got: {actual}.
```

Examples:

| Scenario | Error |
|----------|-------|
| Unknown tool | `"Tool 'wriet_file' is unknown. Did you mean 'write_file'?"` |
| Missing arg | `"Tool 'write_file' requires 'content' argument. Required args: path, content. Got: {\"path\": \"src/main.rs\"}"` |
| Extra arg | `"Tool 'read_file' does not accept 'encoding'. Accepted args: path. Got: {\"path\": \"src/main.rs\", \"encoding\": \"utf-8\"}"` |
| Type mismatch | `"Tool 'read_file' argument 'path' must be a string. Got: 42"` |
| Path not found | `"File not found: src/mian.rs. Did you mean: src/main.rs?"` |

The model learns the correct call format from the error message itself —
no separate documentation injection needed.
