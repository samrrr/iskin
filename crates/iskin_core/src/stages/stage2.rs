//! Stage 2 — Code-level refinement.
//!
//! Pipeline: Expand (architect), system-appended mandatory steps, Concretize,
//! review loop (up to 5 rounds), user review, then Stage 3.
//!
//! Mirrors the Stage 0/1 pattern: the Stage 2 code drives a state machine;
//! each LLM step is a self-contained `Internal` session (or a `Dialogue`
//! session for user review) that signals completion through a terminal tool
//! plus an `on_complete` callback. The filesystem is the working memory
//! between phases (see [`plan`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use iskin_types::tool::ToolRegistry;
use iskin_types::traits::LlmCaller;
use tokio::sync::broadcast;

use super::plan::{self, Verdict};
use crate::stage_machine::{Stage, StageResult};

/// Maximum review rounds before the round-N verdict is final.
const MAX_REVIEW_ROUNDS: u8 = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Expanding,
    Concretizing,
    Reviewing,
    Fixing,
    UserReview,
}

pub struct Stage2 {
    phase: Phase,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    registry: Arc<SessionRegistry>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Advance signal from the user-review dialogue's `on_complete`.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
    expand_done: Arc<AtomicBool>,
    concretize_done: Arc<AtomicBool>,
    review_done: Arc<AtomicBool>,
    fix_done: Arc<AtomicBool>,
    /// Current review round (1-based).
    review_round: u8,
    /// Prevent double-spawn within a phase.
    spawned: bool,
    dialogue_session_id: Option<SessionId>,
}

impl Stage2 {
    pub fn new(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
    ) -> Self {
        Self {
            phase: Phase::Expanding,
            llm,
            registry,
            event_tx,
            advance_signal: Arc::new(Mutex::new(None)),
            expand_done: Arc::new(AtomicBool::new(false)),
            concretize_done: Arc::new(AtomicBool::new(false)),
            review_done: Arc::new(AtomicBool::new(false)),
            fix_done: Arc::new(AtomicBool::new(false)),
            review_round: 0,
            spawned: false,
            dialogue_session_id: None,
        }
    }

    /// Spawn a self-contained `Internal` session, insert it, persist it, and
    /// announce it to the Web UI. `on_complete` fires when the session's
    /// terminal tool runs.
    async fn spawn_internal(
        &self,
        id: &str,
        stream_type: &str,
        system_prompt: String,
        tools: Arc<ToolRegistry>,
        on_complete: Arc<dyn Fn() + Send + Sync>,
    ) {
        let sid = SessionId(id.to_string());
        let mut session = Session::new(
            sid.clone(),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Running,
            SessionMode::Internal,
        )
        .with_runtime(Arc::clone(&self.llm), tools, on_complete, None);
        session.system_prompt = system_prompt;

        let session_ptr = self.registry.insert(session);

        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage2] failed to persist {id}: {e}"
                );
            }
        }

        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: sid.0.clone(),
                label: id.to_string(),
                stream_type: stream_type.to_string(),
                state: SessionState::Running,
            });
        }

        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage2] {stream_type} session '{id}' started"
        );
    }

    async fn spawn_expand(&self) {
        let plan_dir = plan::stage2_dir();
        // Ensure a fresh output directory.
        let _ = std::fs::remove_dir_all(&plan_dir);
        if let Err(e) = std::fs::create_dir_all(&plan_dir) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage2] cannot create {}: {e}",
                plan_dir.display()
            );
        }

        let prompt =
            iskin_prompts::STAGE_2_ARCHITECT.replace("{PLAN_DIR}", &plan_dir.to_string_lossy());

        let done_flag = Arc::clone(&self.expand_done);
        let validate_dir = plan_dir.clone();
        let validate = Box::new(move || plan::validate_plan(&validate_dir, true));
        let tools = Arc::new(crate::tools::stage2_expand_toolset(validate));
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            done_flag.store(true, Ordering::SeqCst);
        });

        self.spawn_internal("stage2_expand", "expand", prompt, tools, on_complete)
            .await;
    }

    fn append_mandatory_steps(&self) {
        let dir = plan::stage2_dir();
        if let Err(e) = plan::append_mandatory_steps(&dir) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage2] failed to append mandatory steps: {e}"
            );
        }
    }

    async fn spawn_concretize(&self) {
        let plan_dir = plan::stage2_dir();
        let prompt =
            iskin_prompts::STAGE_2_CONCRETIZE.replace("{PLAN_DIR}", &plan_dir.to_string_lossy());

        let done_flag = Arc::clone(&self.concretize_done);
        let validate_dir = plan_dir.clone();
        let validate = Box::new(move || plan::validate_plan(&validate_dir, false));
        let tools = Arc::new(crate::tools::stage2_concretize_toolset(validate));
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            done_flag.store(true, Ordering::SeqCst);
        });

        self.spawn_internal(
            "stage2_concretize",
            "concretize",
            prompt,
            tools,
            on_complete,
        )
        .await;
    }

    async fn spawn_review(&self, round: u8) {
        let plan_dir = plan::stage2_dir();
        // Clear any stale sidecar so the reviewer must write a fresh one.
        let _ = std::fs::remove_file(plan::review_path(&plan_dir));

        let prompt =
            iskin_prompts::STAGE_2_REVIEW.replace("{PLAN_DIR}", &plan_dir.to_string_lossy());

        let done_flag = Arc::clone(&self.review_done);
        let validate_dir = plan_dir.clone();
        let validate = Box::new(move || plan::validate_review(&validate_dir));
        let tools = Arc::new(crate::tools::stage2_review_toolset(validate));
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            done_flag.store(true, Ordering::SeqCst);
        });

        self.spawn_internal(
            &format!("stage2_review_{round}"),
            "review",
            prompt,
            tools,
            on_complete,
        )
        .await;
    }

    async fn spawn_fix(&self, round: u8) {
        let plan_dir = plan::stage2_dir();
        let prompt = iskin_prompts::STAGE_2_FIX.replace("{PLAN_DIR}", &plan_dir.to_string_lossy());

        let done_flag = Arc::clone(&self.fix_done);
        let validate_dir = plan_dir.clone();
        let validate = Box::new(move || plan::validate_plan(&validate_dir, false));
        let tools = Arc::new(crate::tools::stage2_fix_toolset(validate));
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            done_flag.store(true, Ordering::SeqCst);
        });

        self.spawn_internal(
            &format!("stage2_fix_{round}"),
            "fix",
            prompt,
            tools,
            on_complete,
        )
        .await;
    }

    async fn spawn_dialogue(&mut self) {
        let id = SessionId("stage2_dialogue".to_string());
        let advance = Arc::clone(&self.advance_signal);
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *advance.lock().expect_log("advance_signal poisoned") = Some(StageResult::Advance(3));
        });

        let tools = Arc::new(crate::tools::stage2_dialogue_toolset());
        let plan_dir = plan::stage2_dir();
        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Idle,
            SessionMode::Dialogue,
        )
        .with_runtime(Arc::clone(&self.llm), tools, on_complete, None);
        session.system_prompt = format!(
            "You are helping the user review the refined plan in `{}`.\n\
             Read plan.md and the item files when the user asks about them.\n\
             If the user accepts the plan, call `advance_from_2_to_next_stage`.\n\
             {{TOOLS}}",
            plan_dir.display()
        );

        let session_ptr = self.registry.insert(session);

        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage2] failed to persist dialogue session: {e}"
                );
            }
        }

        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.0.clone(),
                label: "Plan Review".to_string(),
                stream_type: "dialogue".to_string(),
                state: SessionState::Idle,
            });
        }

        self.dialogue_session_id = Some(id);
        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage2] dialogue session created"
        );
    }

    /// Read the review verdict and transition to the next phase.
    async fn handle_review_verdict(&mut self) {
        let review = plan::read_review(&plan::stage2_dir());
        match review.verdict {
            Verdict::Ok => {
                iskin_logger::log!(iskin_logger::Level::Info, "[stage2] review: ok — accept");
                self.spawn_dialogue().await;
                self.phase = Phase::UserReview;
            }
            Verdict::Destroy => {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage2] review: destroy — plan eliminated; surfacing to user"
                );
                self.spawn_dialogue().await;
                self.phase = Phase::UserReview;
            }
            Verdict::Fixable => {
                if self.review_round < MAX_REVIEW_ROUNDS {
                    iskin_logger::log!(
                        iskin_logger::Level::Info,
                        "[stage2] review round {}: fixable — spawning fix",
                        self.review_round
                    );
                    self.phase = Phase::Fixing;
                } else {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[stage2] review round {} (final): fixable — surviving with errors attached",
                        self.review_round
                    );
                    self.spawn_dialogue().await;
                    self.phase = Phase::UserReview;
                }
            }
        }
        self.spawned = false;
    }
}

impl Stage for Stage2 {
    async fn tick(&mut self) -> StageResult {
        // Dialogue accept → advance.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        match self.phase {
            Phase::Expanding => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_expand().await;
                    return StageResult::Running;
                }
                if self.expand_done.load(Ordering::SeqCst) {
                    self.append_mandatory_steps();
                    self.phase = Phase::Concretizing;
                    self.spawned = false;
                }
            }
            Phase::Concretizing => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_concretize().await;
                    return StageResult::Running;
                }
                if self.concretize_done.load(Ordering::SeqCst) {
                    self.review_round = 1;
                    self.phase = Phase::Reviewing;
                    self.spawned = false;
                }
            }
            Phase::Reviewing => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_review(self.review_round).await;
                    return StageResult::Running;
                }
                if self.review_done.load(Ordering::SeqCst) {
                    self.handle_review_verdict().await;
                }
            }
            Phase::Fixing => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_fix(self.review_round).await;
                    return StageResult::Running;
                }
                if self.fix_done.load(Ordering::SeqCst) {
                    self.review_round += 1;
                    self.phase = Phase::Reviewing;
                    self.spawned = false;
                }
            }
            Phase::UserReview => {
                // Wait for the user to accept (advance_signal, checked above).
            }
        }

        StageResult::Running
    }
}
