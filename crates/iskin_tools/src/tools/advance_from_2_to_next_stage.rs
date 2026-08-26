//! advance_from_2_to_next_stage tool — transitions from Stage 2 to Stage 3.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_2_to_next_stage".into(),
        description: "Transition from Stage 2 plan refinement to Stage 3 verification. \
                     Call this when the user has accepted the final plan."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom2ToNextStageHandler),
    }
}

struct AdvanceFrom2ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom2ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::terminal("advancing to Stage 3"))
    }
}
