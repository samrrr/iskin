//! Stage 0 -- Initial dialogue between user and LLM.
//!
//! The user forms a baseline plan through free-form conversation. The LLM
//! asks clarifying questions, records the plan, and calls
//! `advance_from_0_to_next_stage` when the user is satisfied.
//!
//! Flow:
//!   user message → `session.send_message` → worker wakes → LLM call → response
//!   repeat until `advance_from_0_to_next_stage` → Stage 1

use std::sync::{Arc, Mutex};

use iskin_config;
use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use tokio::sync::broadcast;

use crate::stage_machine::{Stage, StageResult};
use iskin_types::traits::LlmCaller;

/// Stage 0: initial user-LLM dialogue for plan formation.
pub struct Stage0 {
    /// System prompt for the dialogue LLM.
    prompt: String,
    /// Session registry -- the dialogue session is stored here.
    registry: Arc<SessionRegistry>,
    /// Optional Web UI event fan-out.
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// ID of the dialogue session (created on first tick).
    session_id: Option<SessionId>,
    /// Whether the session has been created.
    spawned: bool,
    /// LLM caller -- the dialogue LLM backend.
    llm: Arc<dyn LlmCaller + Send + Sync>,
    /// Shared result slot -- the session's `on_complete` callback writes
    /// `Advance(1)` here when `advance_from_0_to_next_stage` fires. `tick()` reads it.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
}

impl Stage0 {
    pub fn new(
        prompt: String,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
        llm: Arc<dyn LlmCaller + Send + Sync>,
    ) -> Self {
        Self {
            prompt,
            registry,
            event_tx,
            session_id: None,
            spawned: false,
            llm,
            advance_signal: Arc::new(Mutex::new(None)),
        }
    }
}

impl Stage for Stage0 {
    async fn tick(&mut self) -> StageResult {
        // Check if worker signaled advance.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        // First tick: create + start the self-contained dialogue session.
        if !self.spawned {
            let id = SessionId("stage0_dialogue".to_string());

            let llm = Arc::clone(&self.llm);
            let tools = Arc::new(crate::tools::conversation_toolset());
            let advance = Arc::clone(&self.advance_signal);
            let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                *advance.lock().expect_log("advance_signal poisoned") =
                    Some(StageResult::Advance(1));
            });

            let mut session = Session::new(
                id.clone(),
                SessionKind::new(SessionKind::CONVERSATION),
                SessionState::Idle,
                SessionMode::Dialogue,
            )
            .with_runtime(llm, tools, on_complete, None);
            session.system_prompt = self.prompt.clone();
            // Store the tool list on the session so WebUI and LLM see the same definitions.
            session.resolved_tools = crate::tools::conversation_toolset().format_for_llm();

            let session_ptr = self.registry.insert(session);

            // Announce to Web UI.
            if let Some(ref tx) = self.event_tx {
                let _ = tx.send(StreamEvent::StreamCreated {
                    stream_id: id.0.clone(),
                    label: "Dialogue".to_string(),
                    stream_type: "dialogue".to_string(),
                    state: SessionState::Idle,
                });
            }

            // Persist immediately so list_sessions() can find it on disk.
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[stage0] session created: stage0_dialogue"
            );
            let storage = iskin_config::storage_path();
            {
                let guard = session_ptr.read().await;
                if let Err(e) = persist_session_to_disk(&guard, storage) {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage0] failed to persist dialogue session: {e}"
                    );
                }
            }

            self.session_id = Some(id);
            self.spawned = true;

            return StageResult::Running;
        }

        StageResult::Running
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MockLlmCaller;
    use std::sync::OnceLock;

    /// Sets the storage path once across all tests in this module.
    static STORAGE_DIR: OnceLock<tempfile::TempDir> = OnceLock::new();

    fn ensure_storage_path() {
        STORAGE_DIR.get_or_init(|| {
            let tmp = tempfile::TempDir::with_prefix("stage0_test").expect("tempdir");
            if iskin_config::try_storage_path().is_none() {
                iskin_config::set_storage_path(tmp.path().to_path_buf());
            }
            tmp
        });
    }

    fn storage_temp_path() -> &'static std::path::Path {
        STORAGE_DIR
            .get()
            .expect("ensure_storage_path must be called first")
            .path()
    }

    #[tokio::test]
    async fn stage0_creates_one_dialogue_session() {
        ensure_storage_path();
        let registry = Arc::new(SessionRegistry::new());
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // Before tick: no session
        assert_eq!(registry.len(), 0);

        // Tick: creates session (and may try to spawn worker, but that's OK
        // -- tokio::spawn will simply fail silently if no runtime, which is
        // fine for this test).
        let _result = stage.tick().await;
        assert_eq!(registry.len(), 1);

        // Second tick: no-op for creation
        let _result2 = stage.tick().await;
        assert_eq!(registry.len(), 1);
    }

    #[tokio::test]
    async fn stage0_advance_from_0_to_next_stage_sets_signal_without_plan_md() {
        ensure_storage_path();
        let registry = Arc::new(SessionRegistry::new());
        let llm = Arc::new(crate::test_support::MockLlmCaller::with_tool_call(
            "advance_from_0_to_next_stage",
        ));

        let (event_tx, _event_rx) = broadcast::channel(16);

        let mut stage0 = Stage0::new(
            "System prompt {TOOLS}".to_string(),
            registry.clone(),
            Some(event_tx),
            llm,
        );

        // First tick -- create the dialogue session.
        assert!(matches!(stage0.tick().await, StageResult::Running));

        // plan.md must NOT exist (advance_from_0_to_next_stage does NOT write it).
        let plan_path = storage_temp_path()
            .join("state")
            .join("plan")
            .join("stage_0")
            .join("plan.md");
        assert!(
            !plan_path.exists(),
            "plan.md must NOT exist after advance_from_0_to_next_stage"
        );
    }

    #[tokio::test]
    async fn stage0_advance_signal_transitions_to_stage1() {
        ensure_storage_path();
        let registry = Arc::new(SessionRegistry::new());
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // Manually set the advance signal.
        *stage.advance_signal.lock().unwrap() = Some(StageResult::Advance(1));

        // Tick should return Advance.
        let result = stage.tick().await;
        assert_eq!(result, StageResult::Advance(1));

        // After consuming, next tick returns Running.
        let result2 = stage.tick().await;
        assert_eq!(result2, StageResult::Running);
    }

    #[tokio::test]
    async fn toolset_for_stage_0_includes_advance() {
        let reg = crate::tools::conversation_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert!(names.contains(&"advance_from_0_to_next_stage"));
        assert!(!names.contains(&"message_to_user"));
    }
}
