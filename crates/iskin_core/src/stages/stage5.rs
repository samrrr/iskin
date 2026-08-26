//! Stage 5 — Cleanup.
//!
//! Pipeline: N parallel reviewer sessions scan the codebase for cleanliness
//! issues → one merge session dedups → M parallel fix sessions → user review
//! dialogue → pipeline end.
//!
//! Mirrors the Stage 2 pattern: the Stage 5 code drives a state machine; each
//! LLM step is a self-contained `Internal` session (or a `Dialogue` session
//! for user review) that signals completion through a terminal tool plus an
//! `on_complete` callback. The filesystem is the working memory between
//! phases (see [`cleanup`]).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use iskin_types::tool::ToolRegistry;
use iskin_types::traits::LlmCaller;
use tokio::sync::broadcast;

use super::cleanup;
use crate::stage_machine::{Stage, StageResult};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Reviewing,
    Merging,
    Fixing,
    UserReview,
}

pub struct Stage5 {
    phase: Phase,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    registry: Arc<SessionRegistry>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Advance signal from the user-review dialogue's `on_complete`.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
    /// Countdown of outstanding reviewer sessions.
    review_remaining: Arc<AtomicUsize>,
    merge_done: Arc<AtomicBool>,
    /// Countdown of outstanding fix sessions.
    fix_remaining: Arc<AtomicUsize>,
    /// Prevent double-spawn within a phase.
    spawned: bool,
}

impl Stage5 {
    pub fn new(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        registry: Arc<SessionRegistry>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
    ) -> Self {
        Self {
            phase: Phase::Reviewing,
            llm,
            registry,
            event_tx,
            advance_signal: Arc::new(Mutex::new(None)),
            review_remaining: Arc::new(AtomicUsize::new(0)),
            merge_done: Arc::new(AtomicBool::new(false)),
            fix_remaining: Arc::new(AtomicUsize::new(0)),
            spawned: false,
        }
    }

    /// Spawn a self-contained `Internal` session, insert it, persist it, and
    /// announce it to the Web UI.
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
                    "[stage5] failed to persist {id}: {e}"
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
            "[stage5] {stream_type} session '{id}' started"
        );
    }

    async fn spawn_reviewers(&mut self) {
        let reports = cleanup::reports_dir();
        let _ = std::fs::remove_dir_all(&reports);
        if let Err(e) = std::fs::create_dir_all(&reports) {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage5] cannot create {}: {e}",
                reports.display()
            );
        }

        self.review_remaining
            .store(cleanup::REVIEWER_COUNT, Ordering::SeqCst);

        for i in 0..cleanup::REVIEWER_COUNT {
            let report_path = cleanup::review_report_path(i);
            let prompt = iskin_prompts::STAGE_5_REVIEW
                .replace("{REPORT_FILE}", &report_path.display().to_string());

            let remaining = Arc::clone(&self.review_remaining);
            let validate_path = report_path.clone();
            let validate = Box::new(move || cleanup::validate_report(&validate_path));
            let tools = Arc::new(crate::tools::cleanup_review_toolset(validate));
            let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                remaining.fetch_sub(1, Ordering::SeqCst);
            });

            self.spawn_internal(
                &format!("stage5_review_{i}"),
                "review",
                prompt,
                tools,
                on_complete,
            )
            .await;
        }
    }

    async fn spawn_merge(&mut self) {
        let reports = cleanup::reports_dir();
        let master = cleanup::master_report_path();
        let prompt = iskin_prompts::STAGE_5_MERGE
            .replace("{REPORTS_DIR}", &reports.display().to_string())
            .replace("{MASTER_FILE}", &master.display().to_string());

        let done_flag = Arc::clone(&self.merge_done);
        let validate_path = master.clone();
        let validate = Box::new(move || cleanup::validate_report(&validate_path));
        let tools = Arc::new(crate::tools::cleanup_merge_toolset(validate));
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            done_flag.store(true, Ordering::SeqCst);
        });

        self.spawn_internal("stage5_merge", "merge", prompt, tools, on_complete)
            .await;
    }

    async fn spawn_fixes(&mut self) {
        let master = cleanup::master_report_path();
        let findings = cleanup::parse_master(&master);

        if findings.is_empty() {
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage5] no findings — skipping fixes"
            );
            return;
        }

        self.fix_remaining.store(findings.len(), Ordering::SeqCst);

        for (i, finding) in findings.into_iter().enumerate() {
            let finding_json = serde_json::to_string(&finding).unwrap_or_else(|e| {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage5] cannot serialize finding: {e}"
                );
                String::new()
            });
            let prompt = iskin_prompts::STAGE_5_FIX.replace("{FINDING}", &finding_json);

            let remaining = Arc::clone(&self.fix_remaining);
            let tools = Arc::new(crate::tools::cleanup_fix_toolset());
            let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                remaining.fetch_sub(1, Ordering::SeqCst);
            });

            self.spawn_internal(
                &format!("stage5_fix_{i}"),
                "fix",
                prompt,
                tools,
                on_complete,
            )
            .await;
        }
    }

    async fn spawn_dialogue(&mut self) {
        let id = SessionId("stage5_dialogue".to_string());
        let advance = Arc::clone(&self.advance_signal);
        let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            *advance.lock().expect_log("advance_signal poisoned") = Some(StageResult::Advance(6));
        });

        let tools = Arc::new(crate::tools::stage5_dialogue_toolset());
        let master = cleanup::master_report_path();
        let mut session = Session::new(
            id.clone(),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Idle,
            SessionMode::Dialogue,
        )
        .with_runtime(Arc::clone(&self.llm), tools, on_complete, None);
        session.system_prompt =
            iskin_prompts::STAGE_5_DIALOGUE.replace("{MASTER_FILE}", &master.display().to_string());

        let session_ptr = self.registry.insert(session);

        let storage = iskin_config::storage_path();
        {
            let guard = session_ptr.read().await;
            if let Err(e) = persist_session_to_disk(&guard, storage) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage5] failed to persist dialogue session: {e}"
                );
            }
        }

        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.0.clone(),
                label: "Cleanup Review".to_string(),
                stream_type: "dialogue".to_string(),
                state: SessionState::Idle,
            });
        }

        iskin_logger::log!(
            iskin_logger::Level::Info,
            "[stage5] dialogue session created"
        );
    }
}

impl Stage for Stage5 {
    async fn tick(&mut self) -> StageResult {
        // Dialogue accept → end the pipeline.
        if let Some(result) = self
            .advance_signal
            .lock()
            .expect_log("advance_signal poisoned")
            .take()
        {
            return result;
        }

        match self.phase {
            Phase::Reviewing => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_reviewers().await;
                    return StageResult::Running;
                }
                if self.review_remaining.load(Ordering::SeqCst) == 0 {
                    self.phase = Phase::Merging;
                    self.spawned = false;
                }
            }
            Phase::Merging => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_merge().await;
                    return StageResult::Running;
                }
                if self.merge_done.load(Ordering::SeqCst) {
                    self.phase = Phase::Fixing;
                    self.spawned = false;
                }
            }
            Phase::Fixing => {
                if !self.spawned {
                    self.spawned = true;
                    self.spawn_fixes().await;
                    return StageResult::Running;
                }
                if self.fix_remaining.load(Ordering::SeqCst) == 0 {
                    self.phase = Phase::UserReview;
                    self.spawned = false;
                    self.spawn_dialogue().await;
                }
            }
            Phase::UserReview => {
                // Wait for the user to accept (advance_signal, checked above).
            }
        }

        StageResult::Running
    }
}
