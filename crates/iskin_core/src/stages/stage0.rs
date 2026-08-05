//! Stage 0 — Initial dialogue between user and LLM.
//!
//! The user forms a baseline plan through free-form conversation. The LLM
//! asks clarifying questions, records the plan, and calls
//! `advance_to_next_stage` when the user is satisfied.
//!
//! Flow:
//!   user message → enqueue → spawn worker → LLM call → response → user
//!   repeat until `advance_to_next_stage` → write plan.md → Stage 1

use std::sync::{Arc, Mutex};

use iskin_config;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionRegistry,
};
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent};
use iskin_types::tool::{Tool, ToolArgument, ArgumentKind};
use tokio::sync::{broadcast, mpsc, RwLock};
use iskin_types::ToolRegistry;

use crate::stage_machine::{Stage, StageResult};
use iskin_types::traits::{LlmCaller, LlmRequest};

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
    outbound: mpsc::Sender<OutboundAgentMessage>,
    /// LLM caller — the dialogue LLM backend.
    llm: Arc<dyn LlmCaller + Send + Sync>,
    /// Shared result slot — the worker writes `Advance(1)` here when the
    /// `advance_to_next_stage` tool is called. `tick()` reads it.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
}

impl Stage0 {
    pub fn new(
        prompt: String,
        registry: Arc<RwLock<SessionRegistry>>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
        inbound: mpsc::Receiver<InboundUserMessage>,
        outbound: mpsc::Sender<OutboundAgentMessage>,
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

    /// Helper: spawn a worker that runs one LLM step and handles the result.
    fn spawn_worker(
        &self,
        session_ptr: Arc<RwLock<Session>>,
        advance_signal: Arc<Mutex<Option<StageResult>>>,
    ) {
        let outbound = self.outbound.clone();
        let prompt = self.prompt.clone();
        let event_tx = self.event_tx.clone();
        let llm = Arc::clone(&self.llm);
        let stream_id = self
            .session_id
            .as_ref()
            .map(|id| id.0.clone())
            .unwrap_or_default();

        // Spawn without holding the run_state lock.
        // In tests without a tokio runtime, tokio::spawn panics — skip gracefully.
        if tokio::runtime::Handle::try_current().is_err() {
            if let Ok(session) = session_ptr.try_read() {
                if let Ok(mut rs) = session.run_state.lock() {
                    rs.is_running = false;
                }
            }
            return;
        }
        tokio::spawn(async move {
            loop {
                let should_continue = run_worker_step(
                    &session_ptr,
                    &prompt,
                    &llm,
                    &outbound,
                    &event_tx,
                    &advance_signal,
                    &stream_id,
                )
                .await;
                if !should_continue {
                    break;
                }
            }
        });
    }
}

/// Run one worker step: drain pending → LLM call → push result → check continuation.
///
/// Returns `true` if the worker should continue (more pending messages arrived
/// during this step), `false` if the session should go idle.
///
/// Protocol (from docs/specs/state/architecture.md §1.0a):
/// 1. Lock run_state
/// 2. transcript.push(result) — own work first
/// 3. had_pending = !pending_messages.is_empty() — capture BEFORE drain
/// 4. transcript.extend(pending_messages.drain()) — then foreign messages
/// 5. stop = terminal && !had_pending
/// 6. if stop → is_running = false
/// 7. Unlock, spawn next worker if !stop
async fn run_worker_step(
    session_ptr: &Arc<RwLock<Session>>,
    prompt: &str,
    llm: &Arc<dyn LlmCaller + Send + Sync>,
    outbound: &mpsc::Sender<OutboundAgentMessage>,
    event_tx: &Option<broadcast::Sender<StreamEvent>>,
    advance_signal: &Arc<Mutex<Option<StageResult>>>,
    stream_id: &str,
) -> bool {
    let storage = iskin_config::storage_path().clone();

    // ── 1. Build prompt from system prompt + transcript ──
    let llm_input = {
        let session = session_ptr.read().await;
        let transcript_text: String = session
            .messages
            .iter()
            .map(|m| m.render())
            .collect::<Vec<_>>()
            .join("\n");
        format!("{}\n\n{}", prompt, transcript_text)
    };

    // ── 2. Call LLM ──
    let request = LlmRequest::from_prompt(llm_input);
    let (response, is_terminal) = match llm.call(request) {
        Ok(resp) => {
            let terminal = resp.text.contains("advance_to_next_stage");
            (resp.text, terminal)
        }
        Err(e) => {
            iskin_logger::log!(iskin_logger::Level::Error, "[stage0] LLM call failed: {e}");
            ("I'm sorry, I encountered an error.".to_string(), false)
        }
    };

    // ── 3. Handle advance_to_next_stage ──
    if is_terminal {
        if let Err(e) = write_plan_md(session_ptr.clone()).await {
            iskin_logger::log!(iskin_logger::Level::Error, "[stage0] failed plan.md: {e}");
        }
        *advance_signal.lock().expect("advance_signal poisoned") = Some(StageResult::Advance(1));
        let session = session_ptr.read().await;
        let mut rs = session.run_state.lock().expect("run_state poisoned");
        rs.is_running = false;
        return false;
    }

    // ── 4. Push result, drain pending, decide continuation ──
    let should_continue = {
        let mut session = session_ptr.write().await;

        // Push own result first.
        session.push(MessageVariant::model(response.clone()));

        // Collect pending messages, then drop the Mutex guard so we can
        // push them without borrow-conflict.
        let (pending, cont) = {
            let mut rs = session.run_state.lock().expect("run_state poisoned");
            let had_pending = !rs.pending_messages.is_empty();
            let drained: Vec<_> = rs.pending_messages.drain(..).collect();
            let stop = !had_pending;
            if stop {
                rs.is_running = false;
            }
            (drained, !stop)
        };

        // Push foreign messages into transcript AFTER own result.
        for variant in pending {
            session.push(variant);
        }

        cont
    };

    // Persist after all transcript mutations.
    {
        let session = session_ptr.read().await;
        let _ = persist_session_to_disk(&session, &storage);
    }

    // ── 5. Send response to outbound channel ──
    let _ = outbound
        .send(OutboundAgentMessage {
            id: format!("resp_{}", uuid::Uuid::new_v4()),
            text: response.clone(),
            timestamp: chrono::Utc::now(),
        })
        .await;

    // Emit thinking to Web UI.
    if let Some(ref tx) = event_tx {
        let _ = tx.send(StreamEvent::Thinking {
            stream_id: stream_id.to_string(),
            content: response,
            step: None,
            state: SessionState::Active,
        });
    }

    should_continue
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
            let mut session =
                Session::new(id.clone(), SessionKind::Conversation, SessionState::Passive);
            session.system_prompt = self.prompt.clone();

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

            // Spawn the initial worker so the LLM sends the first message.
            self.spawn_worker(session_ptr, Arc::clone(&self.advance_signal));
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
                // Enqueue the message into the session's pending queue.
                {
                    let session = session_ptr.read().await;
                    session.enqueue_message(MessageVariant::User {
                        text: msg.text.clone(),
                    });
                }

                // If worker is idle, spawn it.
                let should_spawn = {
                    let session = session_ptr.read().await;
                    let rs = session.run_state.lock().expect("run_state poisoned");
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
                    let rs = session.run_state.lock().expect("run_state poisoned");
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

// ── Helpers ───────────────────────────────────────────────────────────

/// Write plan.md from the session transcript.
///
/// Extracts the conversation into a free-form markdown document and writes
/// it to `storage_path/state/plan/stage_0/plan.md`.
async fn write_plan_md(session_ptr: Arc<RwLock<Session>>) -> Result<(), String> {
    let session = session_ptr.read().await;

    // Build plan content from the transcript.
    let mut lines: Vec<String> = Vec::new();
    lines.push("# Plan from Stage 0 Dialogue\n".to_string());

    for msg in &session.messages {
        let rendered = msg.render();
        lines.push(rendered);
        lines.push(String::new());
    }

    let plan_content = lines.join("\n");

    // Determine output path.
    let storage = iskin_config::storage_path();
    let plan_dir = storage.join("state").join("plan").join("stage_0");
    std::fs::create_dir_all(&plan_dir).map_err(|e| format!("failed to create plan dir: {e}"))?;

    let plan_path = plan_dir.join("plan.md");
    std::fs::write(&plan_path, plan_content)
        .map_err(|e| format!("failed to write plan.md: {e}"))?;

    iskin_logger::log!(
        iskin_logger::Level::Info,
        "[stage0] plan.md written to {}",
        plan_path.display()
    );

    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────
pub(crate) fn stage0_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Tool {
        name: "advance_to_next_stage".into(),
        description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. Call this when the user indicates they are satisfied with the plan. The current plan.md will be saved and execution will proceed to the next stage.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Brief summary of the plan being advanced".to_string(),
        }],
    });
    reg.register(Tool {
        name: "report_to_main".into(),
        description: "Report findings or results back to the main session.".into(),
        arguments: vec![
            ToolArgument {
                name: "kind_or_status".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The kind or status of the report (e.g. 'info', 'success', 'error').".into(),
            },
            ToolArgument {
                name: "text".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The report body.".into(),
            },
        ],
    });
    reg
}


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
        let rs = session.run_state.lock().unwrap();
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
        let rs = session.run_state.lock().unwrap();
        assert!(
            !rs.pending_messages.is_empty() || rs.is_running,
            "either pending or running after user message"
        );
    }

    #[tokio::test]
    async fn stage0_advance_to_next_stage_writes_plan() {
        ensure_storage_path();
        let _registry = Arc::new(RwLock::new(SessionRegistry::new()));

        // Create a session with some messages.
        let id = SessionId("dialogue".to_string());
        let mut session = Session::new(
            id.clone(),
            SessionKind::Conversation,
            StreamSessionState::Passive,
        );
        session.push(MessageVariant::User {
            text: "Fix build error in iskin-core".to_string(),
        });
        session.push(MessageVariant::model("What build error?"));
        session.push(MessageVariant::User {
            text: "Next stage".to_string(),
        });

        let session_ptr = Arc::new(RwLock::new(session));

        // Call write_plan_md (async, so direct call works in tokio::test).
        write_plan_md(session_ptr).await.unwrap();

        // Verify plan.md exists and has content.
        let plan_path = storage_temp_path()
            .join("state")
            .join("plan")
            .join("stage_0")
            .join("plan.md");
        assert!(
            plan_path.exists(),
            "plan.md should exist at {}",
            plan_path.display()
        );
        let content = std::fs::read_to_string(&plan_path).unwrap();
        assert!(content.contains("Fix build error"));
        assert!(content.contains("What build error?"));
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
        let reg = stage0_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert!(names.contains(&"advance_to_next_stage"));
        assert!(names.contains(&"report_to_main"));
    }
}
