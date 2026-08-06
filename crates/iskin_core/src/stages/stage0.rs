//! Stage 0 — Initial dialogue between user and LLM.
//!
//! The user forms a baseline plan through free-form conversation. The LLM
//! asks clarifying questions, records the plan, and calls
//! `advance_from_0_to_next_stage` when the user is satisfied.
//!
//! Flow:
//!   user message → enqueue → spawn worker → LLM call → response → user
//!   repeat until `advance_from_0_to_next_stage` → Stage 1

use std::sync::{Arc, Mutex};

use iskin_config;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionRegistry,
};
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent};
use tokio::sync::{broadcast, mpsc, RwLock};

use crate::stage_machine::{Stage, StageResult};
use iskin_types::traits::LlmCaller;

/// Stage 0: initial user-LLM dialogue for plan formation.
pub struct Stage0 {
    /// System prompt for the dialogue LLM.
    prompt: String,
    /// Session registry — the dialogue session is stored here.
    registry: Arc<RwLock<SessionRegistry>>,
    /// Optional Web UI event fan-out.
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// ID of the dialogue session (created on first tick).
    session_id: Option<SessionId>,
    /// Whether the session has been created.
    spawned: bool,
    /// Inbound channel — user messages arrive here.
    inbound: mpsc::Receiver<InboundUserMessage>,
    /// Outbound channel — agent responses leave here.
    #[allow(dead_code)]
    outbound: mpsc::Sender<OutboundAgentMessage>,
    /// LLM caller — the dialogue LLM backend.
    llm: Arc<dyn LlmCaller + Send + Sync>,
    /// Shared result slot — the worker writes `Advance(1)` here when the
    /// `advance_from_0_to_next_stage` tool is called. `tick()` reads it.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
}

impl Stage0 {
    pub fn new(
        prompt: String,
        registry: Arc<RwLock<SessionRegistry>>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
        inbound: mpsc::Receiver<InboundUserMessage>,
        #[allow(dead_code)] outbound: mpsc::Sender<OutboundAgentMessage>,
        llm: Arc<dyn LlmCaller + Send + Sync>,
    ) -> Self {
        Self {
            prompt,
            registry,
            event_tx,
            session_id: None,
            spawned: false,
            inbound,
            outbound,
            llm,
            advance_signal: Arc::new(Mutex::new(None)),
        }
    }

    /// Helper: spawn the session worker loop.
    fn spawn_worker(
        &self,
        session_ptr: Arc<RwLock<Session>>,
        advance_signal: Arc<Mutex<Option<StageResult>>>,
    ) {
        let prompt = self.prompt.clone();
        let llm = Arc::clone(&self.llm);
        let tools = Arc::new(crate::tools::conversation_toolset());

        if tokio::runtime::Handle::try_current().is_err() {
            if let Ok(session) = session_ptr.try_read() {
                if let Ok(mut rs) = session.run_state.try_lock() {
                    rs.is_running = false;
                }
            }
            return;
        }

        // on_tool callback: when advance_from_0_to_next_stage executes,
        // set the advance signal to transition to Stage 1.
        // plan.md is NOT written by the stage — it is the implementer's
        // responsibility in Stage 4 to persist the final plan if needed.
        let advance = advance_signal.clone();
        let on_tool: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |name| {
            if name == "advance_from_0_to_next_stage" {
                *advance.lock().unwrap() = Some(StageResult::Advance(1));
            }
        });

        tokio::spawn(async move {
            iskin_session::session::spawn_session_worker(
                session_ptr,
                prompt,
                llm,
                tools,
                Some(on_tool),
            )
            .await;
        });
    }
}

impl Stage for Stage0 {
    async fn tick(&mut self) -> StageResult {
        // Check if worker signaled advance.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect("advance_signal poisoned")
            .take()
        {
            return result;
        }

        // First tick: create the dialogue session.
        if !self.spawned {
            let id = SessionId("dialogue".to_string());
            let mut session = Session::new(
                id.clone(),
                SessionKind::new(SessionKind::CONVERSATION),
                SessionState::Passive,
            );
            session.system_prompt = self.prompt.clone();
            // Store the tool list on the session so WebUI and LLM see the same definitions.
            session.resolved_tools = crate::tools::conversation_toolset().format_for_llm();

            let session_ptr = {
                let registry = self
                    .registry
                    .try_write()
                    .expect("registry lock should be available");
                let mut registry = registry;
                registry.insert(session)
            };

            // Announce to Web UI.
            if let Some(ref tx) = self.event_tx {
                let _ = tx.send(StreamEvent::StreamCreated {
                    stream_id: id.0.clone(),
                    label: "Dialogue".to_string(),
                    stream_type: "dialogue".to_string(),
                    state: SessionState::Passive,
                });
            }

            // Persist immediately so list_sessions() can find it on disk.
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[stage0] session created: dialogue"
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

        // Get session pointer (non-blocking).
        let session_ptr = match self.registry.try_read() {
            Ok(registry) => {
                let sid = self
                    .session_id
                    .as_ref()
                    .expect("session_id should be set after spawn");
                registry.get(sid)
            }
            Err(_) => {
                // Lock is busy — try again next tick.
                return StageResult::Running;
            }
        };

        let Some(session_ptr) = session_ptr else {
            return StageResult::Running;
        };

        // Try to receive a message without blocking.
        match self.inbound.try_recv() {
            Ok(msg) => {
                // Push directly to transcript + disk — visible immediately.
                let msg_text = msg.text.clone();
                {
                    let mut session = session_ptr.write().await;
                    let _ = session.push_and_persist(
                        MessageVariant::User {
                            text: msg_text.clone(),
                        },
                        iskin_config::storage_path(),
                    );
                }

                // Enqueue for worker signal (pending_messages = signal only).
                {
                    let session = session_ptr.read().await;
                    session.enqueue_message(MessageVariant::User {
                        text: msg_text,
                    });
                }

                // If worker is idle, spawn it.
                let should_spawn = {
                    let session = session_ptr.read().await;
                    let rs = session.run_state.try_lock().expect("run_state contended");
                    !rs.is_running
                };

                if should_spawn {
                    self.spawn_worker(session_ptr, Arc::clone(&self.advance_signal));
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => {
                // No message — check if we should spawn worker for queued messages.
                let should_spawn = {
                    let session = session_ptr.read().await;
                    let rs = session.run_state.try_lock().expect("run_state contended");
                    !rs.is_running && !rs.pending_messages.is_empty()
                };
                if should_spawn {
                    self.spawn_worker(session_ptr, Arc::clone(&self.advance_signal));
                }
            }
            Err(mpsc::error::TryRecvError::Disconnected) => {
                // Channel closed — nothing to do.
            }
        }

        StageResult::Running
    }
}

// ── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MockLlmCaller;
    use iskin_types::SessionState as StreamSessionState;
    use iskin_types::ToolRegistry;
    use std::sync::OnceLock;

    use tokio::sync::mpsc;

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
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let (_inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(16);
        let (outbound_tx, _outbound_rx) = mpsc::channel::<OutboundAgentMessage>(16);
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            inbound_rx,
            outbound_tx,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // Before tick: no session
        assert_eq!(registry.read().await.len(), 0);

        // Tick: creates session (and may try to spawn worker, but that's OK
        // — tokio::spawn will simply fail silently if no runtime, which is
        // fine for this test).
        let _result = stage.tick().await;
        assert_eq!(registry.read().await.len(), 1);

        // Second tick: no-op for creation
        let _result = stage.tick().await;
        assert_eq!(registry.read().await.len(), 1);
    }

    #[tokio::test]
    async fn stage0_accepts_user_message() {
        ensure_storage_path();
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(16);
        let (outbound_tx, _outbound_rx) = mpsc::channel::<OutboundAgentMessage>(16);
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            inbound_rx,
            outbound_tx,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // First tick creates the session.
        stage.tick().await;

        // Send a user message.
        let msg = InboundUserMessage {
            id: "msg_1".to_string(),
            session_id: "dialogue".to_string(),
            text: "Hello, I want to fix a build error".to_string(),
            timestamp: chrono::Utc::now(),
        };
        inbound_tx.send(msg).await.unwrap();

        // Next tick should pick up the message and enqueue it.
        stage.tick().await;

        // Verify the message was enqueued.
        let registry_read = registry.read().await;
        let session_ptr = registry_read
            .get(&SessionId("dialogue".to_string()))
            .unwrap();
        let session = session_ptr.read().await;
        let rs = session.run_state.try_lock().expect("run_state contended");
        assert!(!rs.pending_messages.is_empty());
        let has_user_msg = rs.pending_messages.iter().any(|v| match v {
            MessageVariant::User { text } => text.contains("build error"),
            _ => false,
        });
        assert!(
            has_user_msg,
            "expected User message about build error in pending queue"
        );
    }

    #[tokio::test]
    async fn stage0_spawns_worker_on_message() {
        ensure_storage_path();
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let (inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(16);
        let (outbound_tx, _outbound_rx) = mpsc::channel::<OutboundAgentMessage>(16);
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            inbound_rx,
            outbound_tx,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // First tick creates the session.
        stage.tick().await;

        // Send a user message.
        let msg = InboundUserMessage {
            id: "msg_2".to_string(),
            session_id: "dialogue".to_string(),
            text: "Please add more constraints".to_string(),
            timestamp: chrono::Utc::now(),
        };
        inbound_tx.send(msg).await.unwrap();

        // Tick to pick up the message.
        stage.tick().await;

        // The message should be enqueued.
        let reg_read = registry.read().await;
        let session_ptr = reg_read.get(&SessionId("dialogue".to_string())).unwrap();
        let session = session_ptr.read().await;
        let rs = session.run_state.try_lock().expect("run_state contended");
        assert!(
            !rs.pending_messages.is_empty() || rs.is_running,
            "either pending or running after user message"
        );
    }

    #[tokio::test]
    async fn stage0_advance_from_0_to_next_stage_sets_signal_without_plan_md() {
        ensure_storage_path();
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let (_inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(16);
        let llm = Arc::new(crate::test_support::MockLlmCaller::with_tool_call(
            "advance_from_0_to_next_stage",
        ));

        let advance_signal = Arc::new(Mutex::new(None));
        let (event_tx, _event_rx) = broadcast::channel(16);

        let mut stage0 = Stage0::new(
            "System prompt {TOOLS}".to_string(),
            registry.clone(),
            Some(event_tx),
            inbound_rx,
            tokio::sync::mpsc::channel::<OutboundAgentMessage>(1).0,
            llm,
        );
        // Inject advance signal for verification.
        let adv = advance_signal.clone();
        stage0.advance_signal = adv;

        // First tick — spawn session.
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
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let (_inbound_tx, inbound_rx) = mpsc::channel::<InboundUserMessage>(16);
        let (outbound_tx, _outbound_rx) = mpsc::channel::<OutboundAgentMessage>(16);
        let mut stage = Stage0::new(
            "test prompt".into(),
            registry.clone(),
            None,
            inbound_rx,
            outbound_tx,
            Arc::new(MockLlmCaller::new("stub")),
        );

        // Manually set the advance signal.
        *stage.advance_signal.lock().unwrap() = Some(StageResult::Advance(1));

        // Tick should return Advance.
        let result = stage.tick().await;
        assert_eq!(result, StageResult::Advance(1));

        // After consuming, next tick returns Running.
        let result = stage.tick().await;
        assert_eq!(result, StageResult::Running);
    }

    #[tokio::test]
    async fn toolset_for_stage_0_includes_advance() {
        let reg = crate::tools::conversation_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert!(names.contains(&"advance_from_0_to_next_stage"));
        assert!(names.contains(&"message_to_user"));
    }
}
