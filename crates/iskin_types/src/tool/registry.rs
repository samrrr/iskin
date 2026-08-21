// ── Tool Registry ────────────────────────────────────────────────────
#[allow(unused_imports)]
use super::types::{ArgumentKind, Tool, ToolArgument};
use super::validation::{ValidationError, ValidationStage};
use std::collections::HashMap;

/// Master list of all tools and their schemas.
///
/// Each session gets a registry scoped to the tools it is permitted to use
/// (see `tools.md` §3.2 for the availability matrix).
#[derive(Debug, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Tool>,
}

impl ToolRegistry {
    #[must_use]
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
    /// Add a tool to the registry. If a tool with the same name already
    /// exists, it is replaced.
    pub fn register(&mut self, tool: Tool) {
        self.tools.insert(tool.name.clone(), tool);
    }

    /// Look up a tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.tools.get(name)
    }

    /// Iterate over all registered tools.
    pub fn list(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values()
    }

    /// Convenience: all registered tool names.
    #[must_use]
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.keys().map(|s| s.as_str()).collect()
    }

    /// Iterate over all registered tools.
    pub fn iter(&self) -> impl Iterator<Item = &Tool> {
        self.tools.values()
    }

    /// Convert all registered tools to OpenAI-compatible function descriptors.
    /// Returns a `Vec<serde_json::Value>` suitable for the `tools` field
    /// in a chat completion request.
    #[must_use]
    pub fn to_openai_tools(&self) -> Vec<serde_json::Value> {
        self.tools
            .values()
            .map(|t| t.to_openai_function())
            .collect()
    }

    /// Validate a tool call through all 5 stages.
    ///
    /// Returns `Ok(())` if the call is valid through stage 4.
    /// Stage 5 (preconditions) always passes here -- tool-specific checks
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

        // Stage 2: ARGS KNOWN -- no hallucinated argument names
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

        // Stage 5: PRECONDITIONS -- registy always passes; executor handles this.
        Ok(())
    }

    /// Returns a [`ToolRegistry`] pre-populated with the tools for a given stage.
    ///
    /// Stage 0: `advance_from_0_to_next_stage` + `report_to_main`
    /// Stage 1-5: same as `for_session(SessionKind::Impl)`
    /// Generate an LLM-facing description of all tools in this registry.
    ///
    /// One line per tool in the format:
    /// `tool_name { arg: Type, opt_arg?: Type } -- description`
    #[must_use]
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
                "{} {{ {} }} -- {}",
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
    use super::super::types::{is_integer, ToolHandler, ToolOutput};
    use super::*;
    use async_trait::async_trait;

    /// Test stub handler.
    struct TestHandler;
    #[async_trait]
    impl ToolHandler for TestHandler {
        async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
            Ok(ToolOutput::new("test"))
        }
    }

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
            handler: Box::new(TestHandler),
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
            handler: Box::new(TestHandler),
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
            handler: Box::new(TestHandler),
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
        // write requires path and content -- provide neither.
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
        // write requires path AND content -- provide only path.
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
        // read has optional offset/limit -- providing only path is fine.
        let result = reg.validate("read", &serde_json::json!({"path": "src/main.rs"}));
        assert!(result.is_ok());
    }

    // ── Stage 4: TYPES MATCH ─────────────────────────────────────────

    #[test]
    fn test_stage4_type_mismatch_string() {
        let reg = registry_with_read_write();
        // write requires path (string) -- provide integer.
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
        // read offset requires integer -- provide string.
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
            handler: Box::new(TestHandler),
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
            handler: Box::new(TestHandler),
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
            handler: Box::new(TestHandler),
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
        // Stage 5 is handled by the executor -- registry always returns Ok.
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
            handler: Box::new(TestHandler),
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
            handler: Box::new(TestHandler),
        });
        // Non-object with no required args -- should pass.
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
        let err_json = serde_json::to_string(&err).unwrap();
        let back_err: ValidationError = serde_json::from_str(&err_json).unwrap();
        assert_eq!(back_err.stage, ValidationStage::TypesMatch);
        assert_eq!(back_err.message, "bad type");

        let stage: ValidationStage = serde_json::from_str("\"tool_exists\"").unwrap();
        assert_eq!(stage, ValidationStage::ToolExists);
    }

    #[test]
    fn test_format_for_llm() {
        let mut reg = ToolRegistry::new();
        reg.register(Tool {
            name: "read".into(),
            description: "Read a file".into(),
            arguments: vec![ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "File path".into(),
            }],
            handler: Box::new(TestHandler),
        });
        let formatted = reg.format_for_llm();
        assert!(formatted.contains("read { path: String } -- Read a file"));
    }
}
