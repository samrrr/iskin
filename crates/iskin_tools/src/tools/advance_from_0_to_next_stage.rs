//! advance_from_0_to_next_stage tool -- transitions from Stage 0 to Stage 1.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_0_to_next_stage".into(),
        description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                     Call this when the user indicates they are satisfied with the plan. \
                     The current plan.md will be saved and execution will proceed to the next stage."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom0ToNextStageHandler),
    }
}

struct AdvanceFrom0ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom0ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        let plan_path = iskin_config::storage_path()
            .join("state")
            .join("plan")
            .join("stage_0")
            .join("plan.md");
        if !plan_path.exists() {
            return Err(format!(
                "plan.md not found at {} — no plan to advance. Write the plan.md file first.",
                plan_path.display()
            ));
        }
        Ok(ToolOutput::terminal("advancing to Stage 1"))
    }
}
