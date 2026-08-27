//! Stage 5 — Cleanup.
//!
//! Pipeline: N parallel reviewer sessions scan the codebase for cleanliness
//! issues → one merge session dedups → M parallel fix sessions, running
//! alongside a single dialogue session that owns every exchange with the user
//! → pipeline end.
//!
//! Mirrors the Stage 2 pattern: the Stage 5 code drives a state machine; each
//! LLM step is a self-contained `Internal` session (or the `Dialogue` session)
//! that signals completion through a terminal tool plus an `on_complete`
//! callback. The filesystem is the working memory between phases (see
//! [`cleanup`]).
//!
//! Escalation (see `docs/specs/state/stage-5.md`): a fix session that cannot
//! decide how to fix a finding calls `need_info` instead of editing, which
//! writes a question sidecar and ends that session. This stage relays the
//! question to the dialogue session; once the user's answer is recorded the fix
//! session is re-spawned with it. The dialogue session never edits code — code
//! the user asks for is delegated back here as a request, and spawned as a
//! fresh impl session.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use iskin_logger::ExpectLog;
use iskin_session::{
    persist_session_to_disk, MessageVariant, Session, SessionId, SessionKind, SessionMode,
    SessionRegistry,
};
use iskin_types::stream::{SessionState, StreamEvent};
use iskin_types::tool::ToolRegistry;
use iskin_types::traits::LlmCaller;
use tokio::sync::broadcast;

use super::cleanup;
use crate::stage_machine::{Stage, StageResult};

/// Session id of the one session the user talks to in this stage.
const DIALOGUE_ID: &str = "stage5_dialogue";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Reviewing,
    Merging,
    Fixing,
    /// Fixes are running; the dialogue session carries user Q&A until the user
    /// accepts the cleanup.
    Interactive,
}

pub struct Stage5 {
    phase: Phase,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    registry: Arc<SessionRegistry>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Advance signal from the dialogue session's `on_complete`.
    advance_signal: Arc<Mutex<Option<StageResult>>>,
    /// Countdown of outstanding reviewer sessions.
    review_remaining: Arc<AtomicUsize>,
    merge_done: Arc<AtomicBool>,
    /// Outstanding fix sessions — report findings and user requests alike.
    fix_remaining: Arc<AtomicUsize>,
    /// Findings from the master report, by sanitized id — needed to re-spawn a
    /// fix session once its question is answered.
    findings: HashMap<String, cleanup::Finding>,
    /// User-requested fixes, by request id — same reason.
    requests: HashMap<String, cleanup::FixRequest>,
    /// Question ids already relayed to the dialogue session this run.
    relayed: HashSet<String>,
    /// Whether the dialogue session has been told the queue is empty.
    idle_reported: bool,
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
            findings: HashMap::new(),
            requests: HashMap::new(),
            relayed: HashSet::new(),
            idle_reported: false,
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

    /// Send a system message to the dialogue session (wakes its runner).
    async fn notify_dialogue(&self, text: String) {
        let sid = SessionId(DIALOGUE_ID.to_string());
        match self.registry.get(&sid) {
            Some(ptr) => ptr
                .read()
                .await
                .send_message(MessageVariant::System { text }),
            None => iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage5] dialogue session missing — cannot relay: {text}"
            ),
        }
    }

    async fn spawn_reviewers(&mut self) {
        // A fresh cleanup pass starts from an empty slate: stale reports,
        // questions and requests from a previous run must not be picked up.
        for dir in [
            cleanup::reports_dir(),
            cleanup::questions_dir(),
            cleanup::requests_dir(),
        ] {
            let _ = std::fs::remove_dir_all(&dir);
        }
        let reports = cleanup::reports_dir();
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

    /// `on_complete` for a fix session: one less outstanding fix.
    fn fix_on_complete(&self) -> Arc<dyn Fn() + Send + Sync> {
        let remaining = Arc::clone(&self.fix_remaining);
        Arc::new(move || {
            remaining.fetch_sub(1, Ordering::SeqCst);
        })
    }

    /// Spawn (or re-spawn) the fix session for one finding.
    ///
    /// `answer_context` is empty on the first attempt and carries the user's
    /// decision when the session is restarted after a `need_info` escalation.
    ///
    /// A medium-severity finding gets no edit tools on its first attempt — it
    /// must escalate rather than guess. Once the user has answered, the session
    /// is re-spawned with the full toolset.
    async fn spawn_fix_for(&self, finding: &cleanup::Finding, answer_context: &str) {
        let finding_json = serde_json::to_string_pretty(finding).unwrap_or_else(|e| {
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[stage5] cannot serialize finding: {e}"
            );
            String::new()
        });
        let prompt = iskin_prompts::STAGE_5_FIX
            .replace("{FINDING}", &finding_json)
            .replace("{ANSWER_CONTEXT}", answer_context);

        let may_edit = finding.severity.is_auto_fixable() || !answer_context.is_empty();
        let tools = if may_edit {
            crate::tools::cleanup_fix_toolset()
        } else {
            crate::tools::cleanup_escalate_toolset()
        };

        self.fix_remaining.fetch_add(1, Ordering::SeqCst);
        self.spawn_internal(
            &format!("stage5_fix_{}", finding.id),
            "fix",
            prompt,
            Arc::new(tools),
            self.fix_on_complete(),
        )
        .await;
    }

    /// Spawn (or re-spawn) the impl session for a user-requested fix.
    async fn spawn_request_for(&self, request: &cleanup::FixRequest, answer_context: &str) {
        let prompt = iskin_prompts::STAGE_5_REQUEST
            .replace("{REQUEST}", &request.request)
            .replace("{REQUEST_ID}", &request.request_id)
            .replace("{ANSWER_CONTEXT}", answer_context);

        self.fix_remaining.fetch_add(1, Ordering::SeqCst);
        self.spawn_internal(
            &format!("stage5_fix_{}", request.request_id),
            "fix",
            prompt,
            Arc::new(crate::tools::cleanup_fix_toolset()),
            self.fix_on_complete(),
        )
        .await;
    }

    /// Spawn one fix session per finding in the master report.
    async fn spawn_fixes(&mut self) {
        let master = cleanup::master_report_path();
        let findings = cleanup::parse_master(&master);

        if findings.is_empty() {
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage5] no findings — nothing to fix"
            );
            return;
        }

        self.fix_remaining.store(0, Ordering::SeqCst);

        for (i, raw) in findings.into_iter().enumerate() {
            // Ids come from an LLM: make them file-system safe and unique, so a
            // question sidecar always maps back to exactly one finding.
            let mut finding = raw;
            let mut id = cleanup::sanitize_id(&finding.id);
            if self.findings.contains_key(&id) {
                id = format!("{id}_{i}");
            }
            finding.id = id.clone();

            self.spawn_fix_for(&finding, "").await;
            self.findings.insert(id, finding);
        }
    }

    async fn spawn_dialogue(&mut self) {
        let id = SessionId(DIALOGUE_ID.to_string());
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

    /// Relay every question the dialogue session has not seen yet.
    async fn relay_questions(&mut self) {
        for question in cleanup::unanswered_questions(&cleanup::questions_dir()) {
            if !self.relayed.insert(question.finding_id.clone()) {
                continue;
            }
            let id = &question.finding_id;
            let text = format!(
                "Fix session for finding '{id}' cannot decide and asks: {}\n\n\
                 Put this to the user, then call provide_fix_info with \
                 finding_id \"{id}\" and their answer.",
                question.question
            );
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage5] relaying question for '{id}'"
            );
            self.notify_dialogue(text).await;
            self.idle_reported = false;
        }
    }

    /// Re-spawn the fix sessions whose questions the user has answered.
    async fn resume_answered(&mut self) {
        for question in cleanup::take_answered_questions(&cleanup::questions_dir()) {
            let Some(answer) = question.answer.clone() else {
                continue;
            };
            let id = question.finding_id.clone();
            let context = format!(
                "## The user's answer to your question\n\n\
                 You asked: {}\n\n\
                 The user decided: {answer}\n\n\
                 Act on this. Do not ask the same thing again.",
                question.question
            );

            if let Some(finding) = self.findings.get(&id).cloned() {
                self.spawn_fix_for(&finding, &context).await;
            } else if let Some(request) = self.requests.get(&id).cloned() {
                self.spawn_request_for(&request, &context).await;
            } else {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[stage5] answered question '{id}' matches no finding or request"
                );
                continue;
            }

            self.relayed.remove(&id);
            self.idle_reported = false;
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage5] resumed fix for '{id}' (answer received)"
            );
        }
    }

    /// Spawn an impl session for every fix the user has asked for.
    async fn spawn_new_requests(&mut self) {
        for request in cleanup::take_new_requests(&cleanup::requests_dir()) {
            self.spawn_request_for(&request, "").await;
            iskin_logger::log!(
                iskin_logger::Level::Info,
                "[stage5] spawned user-requested fix '{}'",
                request.request_id
            );
            self.requests.insert(request.request_id.clone(), request);
            self.idle_reported = false;
        }
    }

    /// Tell the dialogue session once when nothing is left to do.
    async fn report_idle_if_settled(&mut self) {
        if self.idle_reported
            || self.fix_remaining.load(Ordering::SeqCst) != 0
            || !cleanup::unanswered_questions(&cleanup::questions_dir()).is_empty()
        {
            return;
        }
        self.idle_reported = true;
        self.notify_dialogue(
            "All cleanup fixes are applied and no questions are open. Report the \
             result to the user. If they want more changes, use request_fix; when \
             they are satisfied, call advance_from_5_to_next_stage."
                .to_string(),
        )
        .await;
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
                // The dialogue session goes up first: fix sessions may escalate
                // immediately, and their questions need somewhere to land.
                self.spawn_dialogue().await;
                self.spawn_fixes().await;
                self.phase = Phase::Interactive;
            }
            Phase::Interactive => {
                self.relay_questions().await;
                self.resume_answered().await;
                self.spawn_new_requests().await;
                self.report_idle_if_settled().await;
            }
        }

        StageResult::Running
    }
}
