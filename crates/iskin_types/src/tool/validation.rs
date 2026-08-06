use serde::{Deserialize, Serialize};
// ── Validation ───────────────────────────────────────────────────────

/// Which stage of the 5-stage pipeline rejected the tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationStage {
    /// Stage 1 -- tool name not found in registry.
    ToolExists,
    /// Stage 2 -- at least one argument name is not declared on the tool.
    ArgsKnown,
    /// Stage 3 -- at least one required argument is missing.
    RequiredPresent,
    /// Stage 4 -- at least one argument value does not match its declared type.
    TypesMatch,
    /// Stage 5 -- tool-specific precondition failed (handled by executor).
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
