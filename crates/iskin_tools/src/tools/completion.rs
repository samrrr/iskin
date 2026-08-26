//! Generic terminal "completion" tool with a validation callback.
//!
//! Used by Stage 2's phase-completion tools (`expand_complete`,
//! `concretize_complete`, `review_complete`, `fix_complete`): each has its
//! own name/description but shares the same shape — run a validation closure
//! and, on success, signal terminal (`should_stop = true`).

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

use super::strategy_generation_complete::ValidationFn;

/// Build a terminal completion tool. `validate` runs before completion is
/// signalled: `Ok(())` lets the session finish; `Err(message)` is reported
/// back to the LLM as a tool error so it can fix the files and retry.
#[must_use]
pub fn definition(name: &str, description: &str, validate: ValidationFn) -> Tool {
    Tool {
        name: name.into(),
        description: description.into(),
        arguments: vec![],
        handler: Box::new(CompletionHandler { validate }),
    }
}

struct CompletionHandler {
    validate: ValidationFn,
}

#[async_trait]
impl ToolHandler for CompletionHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        (self.validate)()?;
        Ok(ToolOutput::terminal("complete"))
    }
}
