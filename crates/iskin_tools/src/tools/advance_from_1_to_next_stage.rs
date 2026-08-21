//! advance_from_1_to_next_stage tool -- transitions from Stage 1 to Stage 2.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "advance_from_1_to_next_stage".into(),
        description: "Transition from Stage 1 strategy selection to Stage 2 refinement. \
                     Call this after saving the final chosen plan to \
                     storage/state/plan/stage_1/plan.md. \
                     The user must have approved the plan before calling this."
            .into(),
        arguments: vec![],
        handler: Box::new(AdvanceFrom1ToNextStageHandler),
    }
}

struct AdvanceFrom1ToNextStageHandler;

#[async_trait]
impl ToolHandler for AdvanceFrom1ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        let plan_path = iskin_config::storage_path()
            .join("state")
            .join("plan")
            .join("stage_1")
            .join("plan.md");
        if !plan_path.exists() {
            return Err(format!(
                "plan.md not found at {} — save the chosen plan first using the write tool, then call advance.",
                plan_path.display()
            ));
        }
        Ok(ToolOutput::terminal("advancing to Stage 2"))
    }
}
