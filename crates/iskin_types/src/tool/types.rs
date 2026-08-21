//! Tool definitions, registry, and 5-stage validation pipeline.
//!
//! Every tool call passes through five stages:
//! 1. TOOL EXISTS -- is the tool name in the registry?
//! 2. ARGS KNOWN -- no hallucinated/unknown argument names?
//! 3. REQUIRED PRESENT -- all mandatory args provided?
//! 4. TYPES MATCH -- each arg value matches declared ArgumentKind?
//! 5. PRECONDITIONS -- tool-specific checks (handled by executor, not registry).
//!
//! See `docs/specs/tools/tools.md` for the full specification.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

// ── ToolHandler trait ─────────────────────────────────────────────────

/// Result of a tool execution.
///
/// `should_stop` tells the session worker whether to make another LLM call
/// after this tool. Most tools return `false` (feed the result back and
/// keep going). Terminal tools (advance/complete signals) return `true` —
/// the session stops after them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// Human-readable message returned to the LLM.
    pub message: String,
    /// `true` = stop the session after this tool (terminal).
    /// `false` = continue — feed the result back and call the LLM again.
    pub should_stop: bool,
}

impl ToolOutput {
    /// A normal (non-terminal) output.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            should_stop: false,
        }
    }

    /// A terminal output — the session worker stops after this tool.
    pub fn terminal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            should_stop: true,
        }
    }
}

/// Async handler for a tool -- executes the tool and returns a result.
#[async_trait]
pub trait ToolHandler: Send + Sync {
    /// Execute the tool. Returns `Ok(output)` or `Err(user-visible error message)`.
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String>;
}

// ── Tool definition ──────────────────────────────────────────────────

/// A named function with typed arguments that the LLM can call.
#[derive(Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub arguments: Vec<ToolArgument>,
    #[serde(skip, default = "default_tool_handler")]
    pub handler: Box<dyn ToolHandler>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("arguments", &self.arguments)
            .field("handler", &"<handler>")
            .finish()
    }
}

impl PartialEq for Tool {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.arguments == other.arguments
    }
}

/// Stub handler used as the default when a Tool is deserialized or cloned.
struct StubToolHandler;
#[async_trait]
impl ToolHandler for StubToolHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Err("tool handler not set (deserialized or cloned Tool has no handler)".into())
    }
}

fn default_tool_handler() -> Box<dyn ToolHandler> {
    Box::new(StubToolHandler)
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
    /// A filesystem path -- JSON string with additional preconditions.
    Path,
    /// Any JSON value -- always passes type check.
    Json,
}

impl ArgumentKind {
    /// Human-readable name used in error messages.
    #[must_use]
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
    #[must_use]
    pub fn matches(&self, value: &serde_json::Value) -> bool {
        match self {
            ArgumentKind::String | ArgumentKind::Path => value.is_string(),
            ArgumentKind::Integer => value.is_number() && is_integer(value),
            ArgumentKind::Float => value.is_number(),
            ArgumentKind::Boolean => value.is_boolean(),
            // Json accepts anything -- if the arg exists at all, it passes.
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
pub(crate) fn is_integer(value: &serde_json::Value) -> bool {
    if value.as_i64().is_some() || value.as_u64().is_some() {
        true
    } else if let Some(n) = value.as_f64() {
        n.fract() == 0.0
    } else {
        false
    }
}

// ── OpenAI function calling helpers ────────────────────────────────────

impl Tool {
    /// Convert this tool definition to an OpenAI-compatible function
    /// descriptor for the `tools` array in a chat completion request.
    #[must_use]
    pub fn to_openai_function(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();

        for arg in &self.arguments {
            let type_name = match arg.kind {
                ArgumentKind::String | ArgumentKind::Path => "string",
                ArgumentKind::Integer => "integer",
                ArgumentKind::Float => "number",
                ArgumentKind::Boolean => "boolean",
                ArgumentKind::Json => "object",
            };
            let mut prop = serde_json::Map::new();
            prop.insert(
                "type".to_string(),
                serde_json::Value::String(type_name.to_string()),
            );
            prop.insert(
                "description".to_string(),
                serde_json::Value::String(arg.description.clone()),
            );
            properties.insert(arg.name.clone(), serde_json::Value::Object(prop));

            if arg.required {
                required.push(serde_json::Value::String(arg.name.clone()));
            }
        }

        let mut parameters = serde_json::Map::new();
        parameters.insert(
            "type".to_string(),
            serde_json::Value::String("object".to_string()),
        );
        parameters.insert(
            "properties".to_string(),
            serde_json::Value::Object(properties),
        );
        if !required.is_empty() {
            parameters.insert("required".to_string(), serde_json::Value::Array(required));
        }

        serde_json::json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": parameters,
            }
        })
    }
}

// ── Session kind & availability matrix ────────────────────────────────

/// Opaque session type tag -- defined by the creating stage.
/// The registry does not know its meaning.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKind(String);

impl SessionKind {
    pub fn new(kind: impl Into<String>) -> Self {
        Self(kind.into())
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SessionKind {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}
