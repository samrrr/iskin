//! Tool definitions, registry, and 5-stage validation pipeline.
//!
//! Every tool call passes through five stages:
//! 1. TOOL EXISTS — is the tool name in the registry?
//! 2. ARGS KNOWN — no hallucinated/unknown argument names?
//! 3. REQUIRED PRESENT — all mandatory args provided?
//! 4. TYPES MATCH — each arg value matches declared ArgumentKind?
//! 5. PRECONDITIONS — tool-specific checks (handled by executor, not registry).
//!
//! See `docs/design/tools.md` for the full specification.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

// ── Tool definition ──────────────────────────────────────────────────

/// A named function with typed arguments that the LLM can call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub arguments: Vec<ToolArgument>,
}

/// One argument a [`Tool`] accepts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolArgument {
    pub name: String,
    pub kind: ArgumentKind,
    pub required: bool,
    pub description: String,
}

/// The type of value expected for a [`ToolArgument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentKind {
    /// Any JSON string.
    String,
    /// A JSON number that is an integer (no fractional part).
    Integer,
    /// Any JSON number.
    Float,
    /// A JSON boolean.
    Boolean,
    /// A filesystem path — JSON string with additional preconditions.
    Path,
    /// Any JSON value — always passes type check.
    Json,
}

impl ArgumentKind {
    /// Human-readable name used in error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            ArgumentKind::String => "a string",
            ArgumentKind::Integer => "an integer",
            ArgumentKind::Float => "a number",
            ArgumentKind::Boolean => "a boolean",
            ArgumentKind::Path => "a string (path)",
            ArgumentKind::Json => "any JSON value",
        }
    }

    /// Check whether `value` matches this kind's JSON type.
    pub fn matches(&self, value: &serde_json::Value) -> bool {
        match self {
            ArgumentKind::String | ArgumentKind::Path => value.is_string(),
            ArgumentKind::Integer => value.is_number() && is_integer(value),
            ArgumentKind::Float => value.is_number(),
            ArgumentKind::Boolean => value.is_boolean(),
            // Json accepts anything — if the arg exists at all, it passes.
            ArgumentKind::Json => true,
        }
    }
}

/// True when a JSON number has no fractional part (i.e. it's an integer).
///
/// Checks exact integer representations first (`as_i64`/`as_u64`) to
/// avoid f64 precision loss for large integers (>2^53). Falls back to
/// `fract() == 0.0` only when the value is stored as a float in the
/// JSON document.
fn is_integer(value: &serde_json::Value) -> bool {
    if value.as_i64().is_some() || value.as_u64().is_some() {
        true
    } else if let Some(n) = value.as_f64() {
        n.fract() == 0.0
    } else {
        false
    }
}

// ── Validation ───────────────────────────────────────────────────────

/// Which stage of the 5-stage pipeline rejected the tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationStage {
    /// Stage 1 — tool name not found in registry.
    ToolExists,
    /// Stage 2 — at least one argument name is not declared on the tool.
    ArgsKnown,
    /// Stage 3 — at least one required argument is missing.
    RequiredPresent,
    /// Stage 4 — at least one argument value does not match its declared type.
    TypesMatch,
    /// Stage 5 — tool-specific precondition failed (handled by executor).
    Preconditions,
}

/// A tool call was rejected at a specific validation stage.
///
/// The `message` is human-readable and actionable for the LLM so it can
/// self-correct on its next turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationError {
    pub stage: ValidationStage,
    pub message: String,
}

impl ValidationError {
    pub fn new(stage: ValidationStage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ValidationError {}

// ── Session kind & availability matrix ────────────────────────────────

/// Session kind determines which tools a session is permitted to use.
///
/// See `tools.md` §3.2 for the full availability matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// Leaf session — can only report back to main.
    Conversation,
    /// Orchestrator session — can send messages, create plans, spawn impls, sleep.
    Main,
    /// Worker session — filesystem access + reporting.
    Impl,
}

// ── Tool Registry ────────────────────────────────────────────────────

/// Master list of all tools and their schemas.
///
/// Each session gets a registry scoped to the tools it is permitted to use
/// (see `tools.md` §3.2 for the availability matrix).
#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Tool>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
        }
    }

    /// Create a registry pre-populated with the tools permitted for `kind`.
    ///
    /// The availability matrix (see `tools.md` §3.2):
    ///
    /// | SessionKind    | Tools                                                        |
    /// |----------------|--------------------------------------------------------------|
    /// | `Conversation` | `report_to_main`                                             |
    /// | `Main`         | `send_message`, `create_plan`, `spawn_impl`, `sleep`         |
    /// | `Impl`         | `read`, `write`, `edit`, `delete`, `run_command`, `report_to_main` |
    pub fn for_session(kind: SessionKind) -> Self {
        let mut reg = Self::new();
        match kind {
            SessionKind::Conversation => {
                reg.register(Tool {
                    name: "report_to_main".into(),
                    description: "Report findings or results back to the main session.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "kind_or_status".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The kind or status of the report (e.g. 'info', 'success', 'error').".into(),
                        },
                        ToolArgument {
                            name: "text".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The report body.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "advance_to_next_stage".into(),
                    description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                                 Call this when the user indicates they are satisfied with the plan. \
                                 The current plan.md will be saved and execution will proceed to the next stage.".into(),
                    arguments: vec![ToolArgument {
                        name: "summary".into(),
                        kind: ArgumentKind::String,
                        required: false,
                        description: "Brief summary of the plan being advanced".to_string(),
                    }],
                });
            }
            SessionKind::Main => {
                reg.register(Tool {
                    name: "send_message".into(),
                    description: "Send a message to another session.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "target".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "Target session identifier.".into(),
                        },
                        ToolArgument {
                            name: "text".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The message body.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "create_plan".into(),
                    description: "Create a goal plan.".into(),
                    arguments: vec![ToolArgument {
                        name: "goal".into(),
                        kind: ArgumentKind::String,
                        required: true,
                        description: "Goal description for the plan.".into(),
                    }],
                });
                reg.register(Tool {
                    name: "spawn_impl".into(),
                    description: "Spawn an implementation sub-agent.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "goal".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "Goal description for the sub-agent.".into(),
                        },
                        ToolArgument {
                            name: "files".into(),
                            kind: ArgumentKind::Json,
                            required: false,
                            description: "Optional list of file paths the sub-agent should work with.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "sleep".into(),
                    description: "Pause execution for a number of seconds.".into(),
                    arguments: vec![ToolArgument {
                        name: "seconds".into(),
                        kind: ArgumentKind::Integer,
                        required: true,
                        description: "Number of seconds to sleep.".into(),
                    }],
                });
            }
            SessionKind::Impl => {
                reg.register(Tool {
                    name: "read".into(),
                    description: "Read a file from the filesystem.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "path".into(),
                            kind: ArgumentKind::Path,
                            required: true,
                            description: "Path to the file to read.".into(),
                        },
                        ToolArgument {
                            name: "offset".into(),
                            kind: ArgumentKind::Integer,
                            required: false,
                            description: "Line offset to start reading from.".into(),
                        },
                        ToolArgument {
                            name: "limit".into(),
                            kind: ArgumentKind::Integer,
                            required: false,
                            description: "Maximum number of lines to read.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "write".into(),
                    description: "Write content to a file.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "path".into(),
                            kind: ArgumentKind::Path,
                            required: true,
                            description: "Path to the file to write.".into(),
                        },
                        ToolArgument {
                            name: "content".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "Content to write to the file.".into(),
                        },
                        ToolArgument {
                            name: "overwrite".into(),
                            kind: ArgumentKind::Boolean,
                            required: false,
                            description:
                                "Whether to overwrite an existing file. Defaults to false.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "edit".into(),
                    description: "Edit a file by replacing exact text.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "path".into(),
                            kind: ArgumentKind::Path,
                            required: true,
                            description: "Path to the file to edit.".into(),
                        },
                        ToolArgument {
                            name: "edits".into(),
                            kind: ArgumentKind::Json,
                            required: true,
                            description: "Array of edit operations, each with 'old_text' and 'new_text' fields.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "delete".into(),
                    description: "Delete a file.".into(),
                    arguments: vec![ToolArgument {
                        name: "path".into(),
                        kind: ArgumentKind::Path,
                        required: true,
                        description: "Path to the file to delete.".into(),
                    }],
                });
                reg.register(Tool {
                    name: "run_command".into(),
                    description: "Execute a shell command.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "command".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "Shell command to execute.".into(),
                        },
                        ToolArgument {
                            name: "cwd".into(),
                            kind: ArgumentKind::Path,
                            required: false,
                            description: "Working directory for the command.".into(),
                        },
                    ],
                });
                reg.register(Tool {
                    name: "report_to_main".into(),
                    description: "Report findings or results back to the main session.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "kind_or_status".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The kind or status of the report (e.g. 'info', 'success', 'error').".into(),
                        },
                        ToolArgument {
                            name: "text".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The report body.".into(),
                        },
                    ],
                });
            }
        }
        reg
    }

    /// Add a tool to the registry. If a tool with the same name already
    /// exists, it is replaced.
    pub fn register(&mut self, tool: Tool) {
        self.tools.insert(tool.name.clone(), tool);
    }

    /// Look up a tool by name.
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name)
    }

    /// Iterate over all registered tools.
    pub fn list(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values()
    }

    /// Convenience: all registered tool names.
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.keys().map(|s| s.as_str()).collect()
    }

    /// Validate a tool call through all 5 stages.
    ///
    /// Returns `Ok(())` if the call is valid through stage 4.
    /// Stage 5 (preconditions) always passes here — tool-specific checks
    /// are performed by the executor, not the registry.
    pub fn validate(
        &self,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> Result<(), ValidationError> {
        // Stage 1: TOOL EXISTS
        let tool = self.tools.get(tool_name).ok_or_else(|| {
            let names = self.tool_names().join(", ");
            ValidationError::new(
                ValidationStage::ToolExists,
                format!("Tool '{tool_name}' is unknown. Available tools: {names}.",),
            )
        })?;

        // Stage 2: ARGS KNOWN — no hallucinated argument names
        if let serde_json::Value::Object(args_map) = arguments {
            let declared_names: Vec<&str> =
                tool.arguments.iter().map(|a| a.name.as_str()).collect();
            for key in args_map.keys() {
                if !declared_names.contains(&key.as_str()) {
                    let provided = serde_json::to_string(args_map).unwrap_or_else(|_| "?".into());
                    return Err(ValidationError::new(
                        ValidationStage::ArgsKnown,
                        format!(
                            "Tool '{tool_name}' does not accept '{key}'. Accepted args: {}. Got: {provided}.",
                            declared_names.join(", "),
                        ),
                    ));
                }
            }
        }

        // Stage 3: REQUIRED PRESENT
        let provided_args = match arguments {
            serde_json::Value::Object(map) => map,
            _ => {
                // If arguments isn't an object but tool expects args,
                // treat as all required args missing.
                let required: Vec<&str> = tool
                    .arguments
                    .iter()
                    .filter(|a| a.required)
                    .map(|a| a.name.as_str())
                    .collect();
                if !required.is_empty() {
                    return Err(ValidationError::new(
                        ValidationStage::RequiredPresent,
                        format!(
                            "Tool '{tool_name}' requires '{}'. Provided: {}. Missing: {}.",
                            required[0],
                            arguments,
                            required.join(", "),
                        ),
                    ));
                }
                return Ok(());
            }
        };

        for arg in &tool.arguments {
            if arg.required && !provided_args.contains_key(&arg.name) {
                let missing: Vec<&str> = tool
                    .arguments
                    .iter()
                    .filter(|a| a.required && !provided_args.contains_key(&a.name))
                    .map(|a| a.name.as_str())
                    .collect();
                let provided_keys: Vec<&str> = provided_args.keys().map(|s| s.as_str()).collect();
                let provided_str =
                    serde_json::to_string(&provided_keys).unwrap_or_else(|_| "?".into());
                return Err(ValidationError::new(
                    ValidationStage::RequiredPresent,
                    format!(
                        "Tool '{tool_name}' requires '{missing_arg}'. Provided: {provided_str}. Missing: {missing_list}.",
                        tool_name = tool_name,
                        missing_arg = arg.name,
                        provided_str = provided_str,
                        missing_list = missing.join(", "),
                    ),
                ));
            }
        }

        // Stage 4: TYPES MATCH
        for arg in &tool.arguments {
            if let Some(value) = provided_args.get(&arg.name) {
                if !arg.kind.matches(value) {
                    return Err(ValidationError::new(
                        ValidationStage::TypesMatch,
                        format!(
                            "Tool '{tool_name}' arg '{arg_name}' must be {expected_type}. Got: {actual_value}.",
                            tool_name = tool_name,
                            arg_name = arg.name,
                            expected_type = arg.kind.type_name(),
                            actual_value = serde_json::to_string(value).unwrap_or_else(|_| "?".into()),
                        ),
                    ));
                }
            }
        }

        // Stage 5: PRECONDITIONS — registy always passes; executor handles this.
        Ok(())
    }

    /// Returns a [`ToolRegistry`] pre-populated with the tools for a given stage.
    ///
    /// Stage 0: `advance_to_next_stage` + `report_to_main`
    /// Stage 1–5: same as `for_session(SessionKind::Impl)`
    pub fn toolset_for_stage(stage: u8) -> Self {
        match stage {
            0 => {
                let mut reg = Self::new();
                // Stage 0 dialogue tools.
                reg.register(Tool {
                    name: "advance_to_next_stage".into(),
                    description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                                 Call this when the user indicates they are satisfied with the plan. \
                                 The current plan.md will be saved and execution will proceed to the next stage.".into(),
                    arguments: vec![ToolArgument {
                        name: "summary".into(),
                        kind: ArgumentKind::String,
                        required: false,
                        description: "Brief summary of the plan being advanced".to_string(),
                    }],
                });
                reg.register(Tool {
                    name: "report_to_main".into(),
                    description: "Report findings or results back to the main session.".into(),
                    arguments: vec![
                        ToolArgument {
                            name: "kind_or_status".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The kind or status of the report (e.g. 'info', 'success', 'error').".into(),
                        },
                        ToolArgument {
                            name: "text".into(),
                            kind: ArgumentKind::String,
                            required: true,
                            description: "The report body.".into(),
                        },
                    ],
                });
                reg
            }
            _ => Self::for_session(SessionKind::Impl),
        }
    }

    /// Generate an LLM-facing description of all tools in this registry.
    ///
    /// One line per tool in the format:
    /// `tool_name { arg: Type, opt_arg?: Type } — description`
    pub fn format_for_llm(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for tool in self.tools.values() {
            let args: Vec<String> = tool
                .arguments
                .iter()
                .map(|a| {
                    let marker = if a.required { "" } else { "?" };
                    let type_name = match a.kind {
                        ArgumentKind::String => "String",
                        ArgumentKind::Integer => "Integer",
                        ArgumentKind::Float => "Float",
                        ArgumentKind::Boolean => "Boolean",
                        ArgumentKind::Path => "String",
                        ArgumentKind::Json => "Json",
                    };
                    format!("{}{}: {}", a.name, marker, type_name)
                })
                .collect();
            lines.push(format!(
                "{} {{ {} }} — {}",
                tool.name,
                args.join(", "),
                tool.description
            ));
        }
        lines.join("\n")
    }
}

// ── tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: build a simple read tool.
    fn read_tool() -> Tool {
        Tool {
            name: "read".into(),
            description: "Read a file".into(),
            arguments: vec![
                ToolArgument {
                    name: "path".into(),
                    kind: ArgumentKind::Path,
                    required: true,
                    description: "File path".into(),
                },
                ToolArgument {
                    name: "offset".into(),
                    kind: ArgumentKind::Integer,
                    required: false,
                    description: "Line offset".into(),
                },
                ToolArgument {
                    name: "limit".into(),
                    kind: ArgumentKind::Integer,
                    required: false,
                    description: "Max lines".into(),
                },
            ],
        }
    }

    /// Helper: build a write tool.
    fn write_tool() -> Tool {
        Tool {
            name: "write".into(),
            description: "Write a file".into(),
            arguments: vec![
                ToolArgument {
                    name: "path".into(),
                    kind: ArgumentKind::Path,
                    required: true,
                    description: "File path".into(),
                },
                ToolArgument {
                    name: "content".into(),
                    kind: ArgumentKind::String,
                    required: true,
                    description: "File content".into(),
                },
                ToolArgument {
                    name: "overwrite".into(),
                    kind: ArgumentKind::Boolean,
                    required: false,
                    description: "Allow overwrite".into(),
                },
            ],
        }
    }

    fn registry_with_read() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.register(read_tool());
        reg
    }

    fn registry_with_read_write() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.register(read_tool());
        reg.register(write_tool());
        reg
    }

    // ── Stage 1: TOOL EXISTS ─────────────────────────────────────────

    #[test]
    fn test_stage1_tool_exists_success() {
        let reg = registry_with_read();
        let result = reg.validate("read", &serde_json::json!({"path": "src/main.rs"}));
        assert!(result.is_ok());
    }

    #[test]
    fn test_stage1_unknown_tool() {
        let reg = registry_with_read();
        let result = reg.validate("read_fille", &serde_json::json!({"path": "src/main.rs"}));
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::ToolExists);
                assert!(e.message.contains("read_fille"));
                assert!(e.message.contains("read"));
            }
            Ok(()) => panic!("expected error for unknown tool"),
        }
    }

    // ── Stage 2: ARGS KNOWN ──────────────────────────────────────────

    #[test]
    fn test_stage2_hallucinated_arg() {
        let reg = registry_with_read();
        let result = reg.validate(
            "read",
            &serde_json::json!({"path": "src/main.rs", "encoding": "utf8"}),
        );
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::ArgsKnown);
                assert!(e.message.contains("encoding"));
                assert!(e.message.contains("path"));
            }
            Ok(()) => panic!("expected error for unknown arg"),
        }
    }

    #[test]
    fn test_stage2_extra_args_with_no_declared_args() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "ping".into(),
            description: "Ping".into(),
            arguments: vec![],
        });
        let result = reg.validate("ping", &serde_json::json!({"extra": 1}));
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::ArgsKnown);
                assert!(e.message.contains("extra"));
            }
            Ok(()) => panic!("expected error for unknown arg on tool with no args"),
        }
    }

    // ── Stage 3: REQUIRED PRESENT ────────────────────────────────────

    #[test]
    fn test_stage3_missing_required() {
        let reg = registry_with_read_write();
        // write requires path and content — provide neither.
        let result = reg.validate("write", &serde_json::json!({}));
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::RequiredPresent);
                assert!(e.message.contains("path"));
                assert!(e.message.contains("Missing"));
            }
            Ok(()) => panic!("expected error for missing required arg"),
        }
    }

    #[test]
    fn test_stage3_partial_required() {
        let reg = registry_with_read_write();
        // write requires path AND content — provide only path.
        let result = reg.validate("write", &serde_json::json!({"path": "out.txt"}));
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::RequiredPresent);
                assert!(e.message.contains("content"));
                assert!(e.message.contains("Provided"));
            }
            Ok(()) => panic!("expected error for missing required content"),
        }
    }

    #[test]
    fn test_stage3_optional_arg_missing_is_ok() {
        let reg = registry_with_read();
        // read has optional offset/limit — providing only path is fine.
        let result = reg.validate("read", &serde_json::json!({"path": "src/main.rs"}));
        assert!(result.is_ok());
    }

    // ── Stage 4: TYPES MATCH ─────────────────────────────────────────

    #[test]
    fn test_stage4_type_mismatch_string() {
        let reg = registry_with_read_write();
        // write requires path (string) — provide integer.
        let result = reg.validate(
            "write",
            &serde_json::json!({"path": 42, "content": "hello"}),
        );
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::TypesMatch);
                assert!(e.message.contains("path"));
                assert!(e.message.contains("string"));
            }
            Ok(()) => panic!("expected type error for path as integer"),
        }
    }

    #[test]
    fn test_stage4_type_mismatch_integer() {
        let reg = registry_with_read();
        // read offset requires integer — provide string.
        let result = reg.validate(
            "read",
            &serde_json::json!({"path": "src/main.rs", "offset": "three"}),
        );
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::TypesMatch);
                assert!(e.message.contains("offset"));
                assert!(e.message.contains("integer"));
            }
            Ok(()) => panic!("expected type error for offset as string"),
        }
    }

    #[test]
    fn test_stage4_integer_accepts_whole_number() {
        let reg = registry_with_read();
        let result = reg.validate(
            "read",
            &serde_json::json!({"path": "src/main.rs", "offset": 10}),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn test_stage4_integer_rejects_float_with_fraction() {
        let reg = registry_with_read();
        let result = reg.validate(
            "read",
            &serde_json::json!({"path": "src/main.rs", "offset": 3.5}),
        );
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::TypesMatch);
                assert!(e.message.contains("offset"));
                assert!(e.message.contains("integer"));
            }
            Ok(()) => panic!("expected type error for offset as float with fraction"),
        }
    }

    #[test]
    fn test_stage4_float_accepts_any_number() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "scale".into(),
            description: "Scale something".into(),
            arguments: vec![ToolArgument {
                name: "factor".into(),
                kind: ArgumentKind::Float,
                required: true,
                description: "Scale factor".into(),
            }],
        });
        // Float should accept both integers and floats.
        assert!(reg
            .validate("scale", &serde_json::json!({"factor": 2}))
            .is_ok());
        assert!(reg
            .validate("scale", &serde_json::json!({"factor": 2.5}))
            .is_ok());
    }

    #[test]
    fn test_stage4_boolean_type_check() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "sleep".into(),
            description: "Pause".into(),
            arguments: vec![ToolArgument {
                name: "seconds".into(),
                kind: ArgumentKind::Integer,
                required: true,
                description: "Seconds".into(),
            }],
        });
        // Boolean should fail for integer arg.
        let result = reg.validate("sleep", &serde_json::json!({"seconds": true}));
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().stage, ValidationStage::TypesMatch);
    }

    #[test]
    fn test_stage4_json_accepts_anything() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "generic".into(),
            description: "Anything goes".into(),
            arguments: vec![ToolArgument {
                name: "data".into(),
                kind: ArgumentKind::Json,
                required: true,
                description: "Any json value".into(),
            }],
        });
        assert!(reg
            .validate("generic", &serde_json::json!({"data": "string"}))
            .is_ok());
        assert!(reg
            .validate("generic", &serde_json::json!({"data": 42}))
            .is_ok());
        assert!(reg
            .validate("generic", &serde_json::json!({"data": true}))
            .is_ok());
        assert!(reg
            .validate("generic", &serde_json::json!({"data": {"nested": [1,2,3]}}))
            .is_ok());
    }

    #[test]
    fn test_stage4_path_is_just_string_type() {
        let reg = registry_with_read();
        // Path checks that it's a string; the file-exists precondition
        // is stage 5, handled by the executor.
        assert!(reg
            .validate("read", &serde_json::json!({"path": 123}))
            .is_err());
        assert!(reg
            .validate("read", &serde_json::json!({"path": ""}))
            .is_ok());
    }

    // ── Stage 5: PRECONDITIONS ──────────────────────────────────────

    #[test]
    fn test_stage5_always_passes_in_registry() {
        let reg = registry_with_read();
        // Stage 5 is handled by the executor — registry always returns Ok.
        let result = reg.validate("read", &serde_json::json!({"path": "nonexistent/file.txt"}));
        assert!(result.is_ok());
    }

    // ── Registry operations ──────────────────────────────────────────

    #[test]
    fn test_register_and_get() {
        let mut reg = ToolRegistry::new();
        reg.register(read_tool());
        assert!(reg.get("read").is_some());
        assert!(reg.get("write").is_none());
    }

    #[test]
    fn test_register_overwrites() {
        let mut reg = ToolRegistry::new();
        reg.register(read_tool());
        let new_read = Tool {
            name: "read".into(),
            description: "Updated read".into(),
            arguments: vec![],
        };
        reg.register(new_read);
        let tool = reg.get("read").unwrap();
        assert_eq!(tool.description, "Updated read");
        assert!(tool.arguments.is_empty());
    }

    #[test]
    fn test_list_iterates_all() {
        let reg = registry_with_read_write();
        let names: Vec<&str> = reg.list().map(|t| t.name.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
    }

    #[test]
    fn test_default_is_empty() {
        let reg = ToolRegistry::default();
        assert!(reg.get("anything").is_none());
        assert_eq!(reg.list().count(), 0);
    }

    #[test]
    fn test_validate_non_object_arguments_with_required_args() {
        let reg = registry_with_read_write();
        // If arguments is not an object but the tool has required args,
        // stage 3 should catch it.
        let result = reg.validate("write", &serde_json::json!("not an object"));
        match result {
            Err(e) => {
                assert_eq!(e.stage, ValidationStage::RequiredPresent);
            }
            Ok(()) => panic!("expected error for non-object args"),
        }
    }

    #[test]
    fn test_validate_non_object_arguments_no_required_args() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "ping".into(),
            description: "Ping".into(),
            arguments: vec![ToolArgument {
                name: "timeout".into(),
                kind: ArgumentKind::Integer,
                required: false,
                description: "Timeout ms".into(),
            }],
        });
        // Non-object with no required args — should pass.
        assert!(reg
            .validate("ping", &serde_json::json!("irrelevant"))
            .is_ok());
    }

    #[test]
    fn test_argument_kind_type_names() {
        assert_eq!(ArgumentKind::String.type_name(), "a string");
        assert_eq!(ArgumentKind::Integer.type_name(), "an integer");
        assert_eq!(ArgumentKind::Float.type_name(), "a number");
        assert_eq!(ArgumentKind::Boolean.type_name(), "a boolean");
        assert_eq!(ArgumentKind::Path.type_name(), "a string (path)");
        assert_eq!(ArgumentKind::Json.type_name(), "any JSON value");
    }

    #[test]
    fn test_is_integer_edge_cases() {
        use serde_json::json;
        // Precise integers (serialized without decimal).
        assert!(is_integer(&json!(0)));
        assert!(is_integer(&json!(-42)));
        assert!(is_integer(&json!(100)));
        // Whole number stored as f64 (via JSON parsing of "42.0").
        assert!(is_integer(&json!(42.0)));
        // Fractional.
        assert!(!is_integer(&json!(2.5)));
        // Non-numbers.
        assert!(!is_integer(&json!("42")));
        assert!(!is_integer(&json!(true)));
    }

    #[test]
    fn test_validation_error_display() {
        let err = ValidationError::new(ValidationStage::ToolExists, "Tool 'x' is unknown.");
        assert_eq!(err.to_string(), "Tool 'x' is unknown.");
    }

    #[test]
    fn test_serialization_roundtrip() {
        let tool = read_tool();
        let json = serde_json::to_string(&tool).unwrap();
        let back: Tool = serde_json::from_str(&json).unwrap();
        assert_eq!(back.name, "read");
        assert_eq!(back.arguments.len(), 3);

        let err = ValidationError::new(ValidationStage::TypesMatch, "bad type");
        let json = serde_json::to_string(&err).unwrap();
        let back: ValidationError = serde_json::from_str(&json).unwrap();
        assert_eq!(back.stage, ValidationStage::TypesMatch);
        assert_eq!(back.message, "bad type");

        let stage: ValidationStage = serde_json::from_str("\"tool_exists\"").unwrap();
        assert_eq!(stage, ValidationStage::ToolExists);
    }

    // ── for_session() availability matrix ────────────────────────────

    #[test]
    fn test_for_session_conversation_has_report_to_main_and_advance() {
        let reg = ToolRegistry::for_session(SessionKind::Conversation);
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"report_to_main"));
        assert!(names.contains(&"advance_to_next_stage"));
        // These must NOT be present for Conversation sessions.
        assert!(!names.contains(&"send_message"));
        assert!(!names.contains(&"create_plan"));
        assert!(!names.contains(&"spawn_impl"));
        assert!(!names.contains(&"sleep"));
        assert!(!names.contains(&"read"));
        assert!(!names.contains(&"write"));
        assert!(!names.contains(&"edit"));
        assert!(!names.contains(&"delete"));
        assert!(!names.contains(&"run_command"));
    }

    #[test]
    fn test_for_session_main_has_four_tools() {
        let reg = ToolRegistry::for_session(SessionKind::Main);
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 4);
        assert!(names.contains(&"send_message"));
        assert!(names.contains(&"create_plan"));
        assert!(names.contains(&"spawn_impl"));
        assert!(names.contains(&"sleep"));
        // These must NOT be present for Main sessions.
        assert!(!names.contains(&"report_to_main"));
        assert!(!names.contains(&"read"));
        assert!(!names.contains(&"write"));
        assert!(!names.contains(&"edit"));
        assert!(!names.contains(&"delete"));
        assert!(!names.contains(&"run_command"));
    }

    #[test]
    fn test_for_session_impl_has_six_tools() {
        let reg = ToolRegistry::for_session(SessionKind::Impl);
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 6);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"delete"));
        assert!(names.contains(&"run_command"));
        assert!(names.contains(&"report_to_main"));
        // These must NOT be present for Impl sessions.
        assert!(!names.contains(&"send_message"));
        assert!(!names.contains(&"create_plan"));
        assert!(!names.contains(&"spawn_impl"));
        assert!(!names.contains(&"sleep"));
    }

    #[test]
    fn test_format_for_llm_impl_registry() {
        let reg = ToolRegistry::for_session(SessionKind::Impl);
        let formatted = reg.format_for_llm();
        // Must contain all 6 tools.
        assert!(formatted.contains("read {"));
        assert!(formatted.contains("write {"));
        assert!(formatted.contains("edit {"));
        assert!(formatted.contains("delete {"));
        assert!(formatted.contains("run_command {"));
        assert!(formatted.contains("report_to_main {"));
        // Must NOT contain main-session tools.
        assert!(!formatted.contains("send_message {"));
        assert!(!formatted.contains("create_plan {"));
        assert!(!formatted.contains("spawn_impl {"));
        assert!(!formatted.contains("sleep {"));
    }

    #[test]
    fn test_format_for_llm_conversation_registry() {
        let reg = ToolRegistry::for_session(SessionKind::Conversation);
        let formatted = reg.format_for_llm();
        assert!(formatted.contains("report_to_main"));
        assert!(!formatted.contains("read"));
    }

    #[test]
    fn test_toolset_for_stage_0_has_advance() {
        let reg = ToolRegistry::toolset_for_stage(0);
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"advance_to_next_stage"));
        assert!(names.contains(&"report_to_main"));
    }

    #[test]
    fn test_toolset_for_stage_1_has_impl_tools() {
        let reg = ToolRegistry::toolset_for_stage(1);
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 6);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
        assert!(!names.contains(&"advance_to_next_stage"));
    }
}
