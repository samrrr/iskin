//! Orchestrator components -- shared state passed to stages.
//! The old three-session orchestrator (Conversation/Main/Impl)
//! has been replaced by StageMachine (see `stage_machine.rs`).

use std::sync::{Arc, Mutex};

use iskin_types::config::Limits;
use iskin_types::traits::{LlmCaller, ToolExecutor};

pub struct OrchestratorComponents {
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    pub model: String,
    pub tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    pub limits: Arc<Limits>,
    pub data_dir: std::path::PathBuf,
}
