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
        iskin_logger::log!(
            iskin_logger::Level::Debug,
            "[advance_from_1] checking plan at {}",
            plan_path.display()
        );
        let plan_len = match std::fs::metadata(&plan_path) {
            Ok(meta) => meta.len(),
            Err(_) => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[advance_from_1] plan.md NOT found — refusing to advance to Stage 2"
                );
                return Err(format!(
                    "plan.md not found at {} — save the chosen plan first using the write tool, then call advance.",
                    plan_path.display()
                ));
            }
        };
        if plan_len == 0 {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[advance_from_1] plan.md is empty — refusing to advance to Stage 2"
            );
            return Err(format!(
                "plan.md at {} is empty — write the chosen plan first, then call advance.",
                plan_path.display()
            ));
        }
        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[advance_from_1] plan.md found ({} bytes) — advancing to Stage 2",
            plan_len
        );
        Ok(ToolOutput::terminal("advancing to Stage 2"))
    }
}
