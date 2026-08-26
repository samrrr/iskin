//! advance_from_5_to_next_stage tool — ends the pipeline after Stage 5 cleanup.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_5_to_next_stage".into(),
        description: "Finish the cleanup stage and end the pipeline. Call this after \
                     the user has approved the cleanup results."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom5ToNextStageHandler),
    }
}

struct AdvanceFrom5ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom5ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[advance_from_5] cleanup complete — pipeline finished"
        );
        Ok(ToolOutput::terminal("cleanup complete"))
    }
}
