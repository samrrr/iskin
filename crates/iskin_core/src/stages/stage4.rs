//! Stage 4 — Plan Execution.
//!
//! Executes the verified plan item by item. The Stage 4 code drives a state
//! machine; each item runs in a self-contained `Internal` impl session whose
//! terminal tool is `implementation_complete`. A `Dialogue` orchestrator
//! session is the user's single point of contact and, when all items are
//! resolved, calls `advance_from_4_to_next_stage` to reach Stage 5.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionMode,
    SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use iskin_types::traits::LlmCaller;
use tokio::sync::broadcast;

use super::{execution, plan};
use crate::stage_machine::{Stage, StageResult};

/// The orchestrator session's stable id — the WebUI routes user messages here.
const ORCHESTRATOR_ID: &str = "stage4_orchestrator";

pub struct Stage4 {
    llm: Arc<dyn LlmCaller + Send + Sync>,
    registry: Arc<SessionRegistry>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// The orchestrator's `on_complete` writes `Advance(5)` here.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
    /// Plan dir copied + status column added.
    initialized: bool,
    /// Orchestrator dialogue session created.
    orchestrator_spawned: bool,
    /// The item currently executing.
    current_item: Option<String>,
    /// Set by the current impl session's `on_complete`.
    current_done: Arc<AtomicBool>,
}

impl Stage4 {
    pub fn new(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
    ) -> Self {
        Self {
            llm,
            registry,
            event_tx,
            advance_signal: Arc::new(Mutex::new(None)),
            initialized: false,
            orchestrator_spawned: false,
            current_item: None,
            current_done: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Spawn a self-contained `Internal` impl session and announce it.
    async fn spawn_impl(&self, item: &str) {
        let item_file = execution::stage4_dir().join(format!("{item}.md"));
        let result_file = execution::result_path(item);

        let answer_context = match execution::take_answer(item) {
            Some(ans) => format!("The user provided this additional information:\n\n{ans}"),
            None => "No additional user information was provided.".to_string(),
        };
        let prompt = iskin_prompts::STAGE_4_IMPL
            .replace("{ITEM_FILE}", &item_file.display().to_string())
            .replace("{RESULT_FILE}", &result_file.display().to_string())
            .replace("{ANSWER_CONTEXT}", &answer_context);

        let validate_path = result_file.clone();
        let validate = Box::new(move || execution::validate_result(&validate_path));
        let tools = Arc::new(crate::tools::impl_toolset(validate));
        let resolved = tools.format_for_llm();

        let done_flag = Arc::clone(&self.current_done);
        let on_complete: Arc<dyn Fn() + Send + Sync> =
            Arc::new(move || done_flag.store(true, Ordering::SeqCst));

        let id = SessionId(format!("stage4_impl_{item}"));
        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Running,
            SessionMode::Internal,
        )
        .with_runtime(Arc::clone(&self.llm), tools, on_complete, None);
        session.system_prompt = prompt;
        session.resolved_tools = resolved;

        let session_ptr = self.registry.insert(session);
        self.persist_and_announce(
            &session_ptr,
            id.0.as_str(),
            &format!("Impl: {item}"),
            "impl",
        )
        .await;
    }

    /// Spawn the orchestrator dialogue session (created Idle; it wakes when
    /// the user sends a message or the stage code notifies it).
    async fn spawn_orchestrator(&self) {
        let advance = Arc::clone(&self.advance_signal);
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *advance.lock().expect_log("advance_signal poisoned") = Some(StageResult::Advance(5));
        });

        let tools = Arc::new(crate::tools::stage4_orchestrator_toolset());
        let resolved = tools.format_for_llm();
        let plan_file = execution::plan_path();

        let id = SessionId(ORCHESTRATOR_ID.to_string());
        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Idle,
            SessionMode::Dialogue,
        )
        .with_runtime(Arc::clone(&self.llm), tools, on_complete, None);
        session.system_prompt = iskin_prompts::STAGE_4_ORCHESTRATOR
            .replace("{PLAN_FILE}", &plan_file.display().to_string());
        session.resolved_tools = resolved;

        let session_ptr = self.registry.insert(session);
        self.persist_and_announce(
            &session_ptr,
            ORCHESTRATOR_ID,
            "Execution Orchestrator",
            "orchestrator",
        )
        .await;
    }

    /// Persist a freshly inserted session and announce it to the Web UI.
    async fn persist_and_announce(
        &self,
        session_ptr: &Arc<tokio::sync::RwLock<Session>>,
        id: &str,
        label: &str,
        stream_type: &str,
    ) {
        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage4] failed to persist {id}: {e}"
                );
            }
        }

        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.to_string(),
                label: label.to_string(),
                stream_type: stream_type.to_string(),
                state: SessionState::Running,
            });
        }

        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage4] {stream_type} session '{id}' started"
        );
    }

    /// Send a system message to the orchestrator (wakes its runner).
    async fn notify_orchestrator(&self, text: String) {
        let sid = SessionId(ORCHESTRATOR_ID.to_string());
        if let Some(ptr) = self.registry.get(&sid) {
            ptr.read()
                .await
                .send_message(MessageVariant::System { text });
        }
    }

    async fn notify_all_done(&self) {
        self.notify_orchestrator(
            "All plan items are resolved. Review the plan and call \
             advance_from_4_to_next_stage."
                .to_string(),
        )
        .await;
    }

    async fn notify_need_info(&self, item: &str, question: &str) {
        self.notify_orchestrator(format!(
            "Item '{item}' needs information: {question}. Relay this to the user \
             and wait for their answer."
        ))
        .await;
    }

    /// Record the current item's outcome from its result file.
    async fn finish_item(&mut self, item: &str) {
        let result = execution::read_result(&execution::result_path(item));
        let status = match result.status {
            execution::ItemStatus::Done => execution::STATUS_DONE,
            execution::ItemStatus::Failed => execution::STATUS_FAILED,
            execution::ItemStatus::NeedInfo => execution::STATUS_NEED_INFO,
        };
        match execution::set_status(&execution::stage4_dir(), item, status) {
            Ok(()) => iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage4] item '{item}' → {status}"
            ),
            Err(e) => iskin_logger::log!(iskin_logger::Level::Warning, "[stage4] {e}"),
        }
        self.current_item = None;

        if status == execution::STATUS_NEED_INFO {
            self.notify_need_info(item, &result.question).await;
        } else if execution::all_resolved(&execution::stage4_dir()) {
            self.notify_all_done().await;
        }
    }
}

impl Stage for Stage4 {
    async fn tick(&mut self) -> StageResult {
        // Orchestrator accepted → Stage 5.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        // Init the plan dir (wait for Stage 2 output if not ready).
        if !self.initialized {
            match execution::init_plan_dir(&plan::stage3_dir(), &execution::stage4_dir()) {
                Ok(()) => self.initialized = true,
                Err(e) => {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage4] plan not ready: {e}"
                    );
                    return StageResult::Running;
                }
            }
        }

        // Spawn the orchestrator once.
        if !self.orchestrator_spawned {
            self.spawn_orchestrator().await;
            self.orchestrator_spawned = true;
            return StageResult::Running;
        }

        // If an item is executing, wait for it to finish.
        if let Some(item) = self.current_item.clone() {
            if self.current_done.load(Ordering::SeqCst) {
                self.finish_item(&item).await;
            }
            return StageResult::Running;
        }

        // Re-queue any need-info items whose answer arrived.
        match execution::re_queue_answered(&execution::stage4_dir()) {
            Ok(requeued) => {
                for item in requeued {
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage4] re-queued '{item}' (answer received)"
                    );
                }
            }
            Err(e) => iskin_logger::log!(iskin_logger::Level::Warning, "[stage4] {e}"),
        }

        // Pick the next queued item.
        if let Some(item) = execution::next_queued(&execution::stage4_dir()) {
            if let Err(e) = execution::set_status(
                &execution::stage4_dir(),
                &item,
                execution::STATUS_IN_PROGRESS,
            ) {
                iskin_logger::log!(iskin_logger::Level::Warning, "[stage4] {e}");
                return StageResult::Running;
            }
            // Reset the completion flag BEFORE spawning: the runner may
            // complete during `spawn_impl`'s awaits, and a later reset would
            // clobber the `on_complete` signal.
            self.current_item = Some(item.clone());
            self.current_done.store(false, Ordering::SeqCst);
            self.spawn_impl(&item).await;
        }

        StageResult::Running
    }
}
