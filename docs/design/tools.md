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

### 3.1 Conversation Session Tools

| Tool | Arguments | Description |
|------|-----------|-------------|
| `report_to_main` | `kind: String (required)`, `text: String (required)` | Send intent to main session. `kind`: `"new_task"` (user wants a new task) or `"modify_current"` (user wants to change the currently running task). |

The conversation session has exactly one tool. It classifies every user message into one
of two intents and forwards it to the main session. No direct user messaging — the main
session decides what the user sees.

### 3.2 Main Session Tools

| Tool | Arguments | Description |
|------|-----------|-------------|
| `send_message` | `target: String (required)`, `text: String (required)` | Send a message. `target` = `"user"` (routes to conversation session → user) or a session_id of a specific implementation session (sends clarification/data to that Impl). |
| `create_plan` | `goal: String (required)` | Create a plan from an intent |
| `spawn_impl` | `goal: String (required)`, `files: Vec<String> (optional)` | Spawn an implementation session |
| `sleep` | — | Go Passive, wait for implementation sessions to report |

### 3.3 Implementation Session Tools

| Tool | Arguments | Description |
|------|-----------|-------------|
| `report_to_main` | `status: String (required)`, `text: String (required)` | Report to main session. `status`: `"solved"` (task completed — summary of what was done), `"need_info"` (stuck — a single clear question), `"failed"` (unrecoverable — honest description of the blocker). Replaces the old `TaskSolved`/`InsufficientData`/`TaskFailed` terminal action variants — one tool, three statuses. |
| `read_file` | `path: Path (required)` | Read a file from disk |
| `write_file` | `path: Path (required)`, `content: String (required)` | Write a file to disk |
| `run_command` | `command: String (required)`, `cwd: Path (optional)` | Execute a shell command |
| `delete_file` | `path: Path (required)` | Delete a file (moves to trash) |

`report_to_main` is the ONLY way an implementation session communicates. No other
message tools. The three statuses cover all termination cases.

### 3.4 Future Tools (M4+)

| Tool | Arguments | Description |
|------|-----------|-------------|
| `search_code` | `query: String (required)`, `path: Path (optional)` | Search codebase (grep/ripgrep) |
| `list_dir` | `path: Path (required)` | List directory contents |
| `fetch_url` | `url: String (required)` | Fetch a URL (read-only) |
| `git_status` | `path: Path (optional)` | Show git status |
| `git_diff` | `path: Path (optional)` | Show git diff |
| `git_commit` | `message: String (required)` | Git commit |
| `compact` | — | Request compaction (model-initiated) |

## 4. Tool Execution Flow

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

### 4.1 Rejection Flow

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

## 5. Tool Result Schema

```rust
pub struct ToolResult {
    pub tool: String,        // name of the called tool
    pub ok: bool,            // false = rejected before execution
    pub output: String,      // tool's stdout / return value (empty if ok=false)
    pub error: Option<String>, // present only when ok=false — actionable error message
}
```

### 5.1 Error Message Template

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
