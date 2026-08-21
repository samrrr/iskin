//! strategy_generation_complete tool — signals that a strategy generation
//! session has finished writing its plan files.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

/// Validation callback run before completion is signalled: `Ok(())` lets the
/// session finish; `Err(message)` is reported back to the LLM as a tool error
/// (with the specific problem) so it can fix the files and retry.
pub type ValidationFn = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

#[must_use]
pub fn definition(validate: ValidationFn) -> Tool {
    Tool {
        name: "strategy_generation_complete".into(),
        description: "Call this when you have finished generating and writing all strategy \
                     plan files to disk. Signals that this generation stream is complete."
            .into(),
        arguments: vec![],
        handler: Box::new(StrategyGenerationCompleteHandler { validate }),
    }
}

struct StrategyGenerationCompleteHandler {
    validate: ValidationFn,
}

#[async_trait]
impl ToolHandler for StrategyGenerationCompleteHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        // Validate the written plans first; a non-Ok result is reported back
        // to the LLM as a tool error so it can fix the files and retry.
        (self.validate)()?;
        Ok(ToolOutput::terminal("strategy generation complete"))
    }
}
