# Tool Design Rules

Status: 📋 DESIGN (2026-08-04).

Every tool in IskIn obeys these rules. No exceptions.

## 1. Self-Documenting

A tool must answer three questions immediately:

- **What is this?** — the name is the tool's identity. It must be a single
  verb or verb phrase: `read`, `write`, `edit`, `run_command`.
  Not `FileReaderTool`.

- **What does it do?** — the description is one sentence explaining the
  tool's purpose. No paragraphs, no examples, no markdown.

- **When should I use it?** — the LLM decides based on the description
  and argument types. The tool must not rely on the LLM guessing.

## 2. Typed Arguments

Every argument has a declared type. No `any`, no `object`, no free-form
maps. The LLM sees the argument list with types and required/optional flags.

Types are validated before execution. If the LLM sends `42` where a
`Path` is expected — the tool does not execute. The LLM gets an error
telling it exactly which argument was wrong and what type was expected.

## 3. Error Feedback — Actionable, Specific, Self-Correcting

LLMs make mistakes. DeepSeek makes many. This cannot be fixed at the model
level — it must be fixed at the tool level.

**Every error the LLM receives must answer:**
- What went wrong?
- Where exactly is the mistake? (which tool, which argument)
- What should the LLM do instead?

**Bad error (never do this):**
```
Error: invalid arguments
```

**Good error:**
```
Tool 'read' requires 'path'. Provided args: {}. Missing: path.
```

**Even better — suggest a fix:**
```
Tool 'read' arg 'path' must be a string. Got: 42.
To fix: send { "tool": "read", "arguments": { "path": "src/main.rs" } }
```

### Error template

```
Tool '{tool_name}' — {what_went_wrong}. Got: {actual}. {suggestion}
```

Five validation stages — each with its own template:

| Stage | What | Error |
|-------|------|-------|
| TOOL EXISTS | Unknown tool name | `"Tool '{name}' is unknown. Available tools: {list}."` |
| ARGS KNOWN | Hallucinated argument | `"Tool '{name}' does not accept '{bad_arg}'. Accepted args: {list}. Got: {provided}."` |
| REQUIRED PRESENT | Missing required arg | `"Tool '{name}' requires '{missing_arg}'. Provided: {provided}. Missing: {list}."` |
| TYPES MATCH | Wrong type | `"Tool '{name}' arg '{arg}' must be {expected_type}. Got: {actual_value}."` |
| PRECONDITIONS | File not found, etc. | `"Tool '{name}': {specific_check}. {suggestion}."` |

The LLM receives this error as a `ToolResult` in its transcript.
On the next turn, it sees the error and self-corrects.

## 4. Success Output — Clear Result

When a tool succeeds, the output must make it obvious:

- **What was the result?** — file content, command stdout, confirmation message.
- **Enough context to use it** — a single byte is not useful.

**Good:**
```
File read: src/main.rs (143 lines, 3942 bytes)
fn main() {
    println!("Hello, world!");
}
```

**Bad:**
```
OK
```

## 5. ToolResult Schema

Every tool call produces a `ToolResult`:

```rust
pub struct ToolResult {
    pub tool: String,          // name of the called tool
    pub ok: bool,              // false = rejected BEFORE execution
    pub output: String,        // tool's output (empty if ok=false)
    pub error: Option<String>, // present only when ok=false
}
```

- `ok: false` — the tool was NOT executed. The error explains why.
- `ok: true` — the tool executed. The output contains the result.
- The error message is ALWAYS actionable — the LLM can fix the mistake
  on the next turn by reading the error.

## 6. Validation Is Deterministic

Tool validation is pure Rust code — no LLM involved. The same input
always produces the same result. The LLM cannot "convince" the tool to
accept a bad call.

Five stages, in order, every time:

1. TOOL EXISTS — is this tool in the registry?
2. ARGS KNOWN — do all argument names match the tool's declared args?
3. REQUIRED PRESENT — are all required arguments provided?
4. TYPES MATCH — does each argument's value match its declared type?
5. PRECONDITIONS — tool-specific checks (file exists, path is safe, etc.)

Any stage can reject. The call never reaches execution if validation fails.

## 7. Tool Registry Is the Source of Truth

All tools are registered in a `ToolRegistry`. The registry holds:
- The tool's name, description, and argument list.
- Validation logic (deterministic code, not LLM).
- Execution logic.

The registry generates the OpenAI `tools` array sent with every request
(`to_openai_tools()`) — each tool describes itself to the LLM automatically,
including per-argument types and descriptions. Tool definitions are not part
of the system prompt text. Adding a tool to the registry is the only step
needed to make it available.
