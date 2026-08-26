//! advance_from_4_to_next_stage tool — transitions from Stage 4 to Stage 5.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_4_to_next_stage".into(),
        description: "Transition from Stage 4 plan execution to Stage 5 cleanup. \
                     Call this when every plan item is done or failed."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom4ToNextStageHandler),
    }
}

struct AdvanceFrom4ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom4ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::terminal("advancing to Stage 5"))
    }
}
