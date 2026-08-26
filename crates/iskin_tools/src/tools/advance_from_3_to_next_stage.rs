//! advance_from_3_to_next_stage tool — transitions from Stage 3 to Stage 4.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_3_to_next_stage".into(),
        description: "Transition from Stage 3 plan verification to Stage 4 execution. \
                     Call this after the user has approved the verified plan."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom3ToNextStageHandler),
    }
}

struct AdvanceFrom3ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom3ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[advance_from_3] advancing to Stage 4"
        );
        Ok(ToolOutput::terminal("advancing to Stage 4"))
    }
}
