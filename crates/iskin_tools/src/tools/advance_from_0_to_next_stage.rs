//! advance_from_0_to_next_stage tool — transitions from Stage 0 to Stage 1.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler};

pub fn definition() -> Tool {
    Tool {
        name: "advance_from_0_to_next_stage".into(),
        description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                     Call this when the user indicates they are satisfied with the plan. \
                     The current plan.md will be saved and execution will proceed to the next stage."
            .into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Brief summary of the plan being advanced".to_string(),
        }],
        handler: Box::new(AdvanceFrom0ToNextStageHandler),
    }
}

struct AdvanceFrom0ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom0ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<String, String> {
        Ok("advancing to Stage 1".to_string())
    }
}
