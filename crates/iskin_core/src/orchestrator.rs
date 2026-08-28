//! Orchestrator components -- shared state passed to stages.
//! The old three-session orchestrator (Conversation/Main/Impl)
//! has been replaced by StageMachine (see `stage_machine.rs`).

use std::sync::Arc;

use iskin_types::traits::LlmCaller;

pub struct OrchestratorComponents {
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    pub model: String,
}
