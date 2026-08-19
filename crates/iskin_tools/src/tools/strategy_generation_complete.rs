//! strategy_generation_complete tool — signals that a strategy generation
//! session has finished writing its plan files.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

pub fn definition() -> Tool {
    Tool {
        name: "strategy_generation_complete".into(),
        description: "Call this when you have finished generating and writing all strategy \
                     plan files to disk. Signals that this generation stream is complete."
            .into(),
        arguments: vec![],
        handler: Box::new(StrategyGenerationCompleteHandler),
    }
}

struct StrategyGenerationCompleteHandler;

#[async_trait]
impl ToolHandler for StrategyGenerationCompleteHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::terminal("strategy generation complete"))
    }
}
