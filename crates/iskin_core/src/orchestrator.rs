//! Three-session orchestrator — replaced by StageMachine (M4+).
//!
//! Legacy implementation session helpers retained for future use.
#![allow(dead_code)]
//!
//! Wires three concurrent sessions over tokio mpsc channels:
//!
//! ```text
//! inbound ─▶ Conversation ─IntentRequest─▶ MainSession ─ImplementationJob─▶ Implementation worker
//! outbound ◀─ Conversation ◀─IntentOutcome─ MainSession ◀─StepResult─ (AgentCore loop)
//! ```
//!
//! - **Conversation** consumes [`InboundUserMessage`]s, forwards the intent
//!   (M2.3: the raw text, decomposition comes in M2.6) to the main session, and turns
//!   the main session's outcome into an [`OutboundAgentMessage`] (`resp_<uuid>`, per
//!   `docs/design/api-contract.md`).
//! - **MainSession** plans and delegates, never acts. M2.3: dummy planning — one
//!   [`ImplementationJob`] per intent, awaits its [`StepResult`], reports back
//!   (real planning comes in M2.4).
//!   M2.9: with a planner, independent plan leaves execute concurrently
//!   via `FuturesUnordered` up to [`Limits::max_parallel_impls`] cap.
//! - **Implementation** wraps the `AgentCore::run_once` pipeline in a feedback loop
//!   (pending facts → run_once → feedback fact → repeat) until the LLM
//!   reports completion (report_to_main with status "solved") or the step cap is reached. Each
//!   job runs on its own `spawn_blocking` task so independent leaves can
//!   execute concurrently (M2.9).
//!
//! Shutdown cascades through channel closure: when the binary drops the
//! inbound sender or the outbound receiver, Conversation exits (which
//! closes the main session's channels, which closes the implementation worker's job channel).
//! Outbound-receiver drop is detected proactively by watching
//! `outbound.closed()` in the idle select; while a message is in flight,
//! a failed send also triggers clean shutdown. Every exit path logs its
//! cause (TR2).
//!
//! `iskin_core` never sees HTTP/axum (W3): the binary owns the channel ends.

use std::sync::{Arc, Mutex};

use chrono::Utc;
use iskin_logger::Level as LogLevel;
use iskin_prompts::render_core_prompt;
use tokio::sync::{broadcast, mpsc};

use iskin_types::config::Limits;

use crate::auto_save_transcript::AutoSaveTranscript;
use iskin_session::{
    compact_session_with_text, compute_compaction_layout, default_compaction_text,
    persist_session_to_disk, session_needs_compaction, CompactionLayout, FactItem, Message,
    MessageVariant, Session, SessionId, SessionRegistry, Transcript,
};
use iskin_types::stream::{
    InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent, StreamEventStatus,
};
use iskin_types::traits::{LlmCaller, LlmRequest, ToolExecutor};
use iskin_types::{Action, ActionResult, FactId, Goal, IskinError, StepResult, ToolRegistry};

use crate::fact_feed::FactFeed;
use crate::parse_transition;

// ── Shared component wrappers (M2.9) ──────────────────────────────────────

/// Thin adapter: wraps an `Arc<Mutex<Box<dyn ToolExecutor>>>` so multiple
/// implementation workers can share one executor.
#[allow(dead_code)]
struct SharedToolExecutor {
    inner: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
}

impl ToolExecutor for SharedToolExecutor {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
        self.inner
            .lock()
            .expect("tool executor mutex poisoned")
            .execute(action)
    }
}

const RESULT_SUMMARY_MAX_CHARS: usize = 400;

/// Pre-built components the orchestrator hands to its sessions — the
/// same set the implementation session is wired from, plus knobs. Wrapped for concurrent
/// access so multiple implementation workers can share one store / executor (M2.9).
///
/// Mutable components (`ToolExecutor`) are behind
/// `Arc<Mutex<...>>`. Read-only components (`LlmCaller`, `Selector`,
/// `EntityGraph`) are `Arc<dyn Trait + Send + Sync>` — cheaply cloned
/// per worker.
///
/// `planner` is optional: when set the main session decomposes intents
/// into [`Plan`]s (M2.4b); when `None` the M2.3 dummy path (one ImplementationJob
/// per intent) is used.
pub struct OrchestratorComponents {
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    /// Optional separate LLM for the Conversation session. When `None`,
    /// the Conversation shares `llm_caller` with implementation sessions.
    pub conv_llm_caller: Option<Arc<dyn LlmCaller + Send + Sync>>,
    pub tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    pub limits: Arc<Limits>,
    /// Hard cap on `run_once` iterations per implementation job. Comes from
    /// configuration via the binary (P13 — no magic numbers in logic).
    #[allow(dead_code)]
    pub max_impl_steps: usize,
    /// Optional fan-out of live stream lifecycle/thinking events to WS
    /// clients (Web UI). `None` disables emission (tests, CLI mode).
    pub stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Optional session registry for M3.4. When `Some`, sessions are loaded
    /// from disk on startup and persisted through the registry.
    /// When `None` (tests, CLI mode), falls back to direct filesystem writes.
    pub session_registry: Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    /// Resolved data directory for persisting session transcripts.
    /// Defaults to `.` when not configured.
    pub data_dir: std::path::PathBuf,
}

/// The three-session orchestrator. Constructed once, then consumed by
/// [`Orchestrator::run`], which drives all three sessions to completion.
pub struct Orchestrator {
    components: OrchestratorComponents,
}

/// MainSession → Implementation: one unit of work for the implementation pipeline.
#[allow(dead_code)]
struct ImplementationJob {
    goal: Goal,
    /// Uncompressable context for this job (M2.5). When set, its facts are
    /// re-injected on every `run_once` step and its instructions/files are
    /// pinned at the top of every prompt — they survive compaction.
    pinned: Option<iskin_types::pinned::PinnedContext>,
    /// Session id used for Web UI stream events (`impl_<leaf>`); `None`
    /// disables per-step event emission for this job.
    stream_id: Option<String>,
    /// M3.6: when set, this job continues a previous implementation session
    /// that escalated. The old transcript messages are pre-populated and the
    /// user's response is appended, so the LLM sees full context.
    resume_from: Option<Session>,
    /// M3.6: the user's response to the escalation, injected into the
    /// resumed transcript after the resumption marker so the LLM sees it.
    user_response: Option<String>,
}

fn emit_stream_event(sender: Option<&broadcast::Sender<StreamEvent>>, event: StreamEvent) {
    if let Some(sender) = sender {
        let _ = sender.send(event);
    }
}

/// Components shared across parallel implementation workers (M2.9).
///
/// Each `spawn_blocking` task receives a clone of this `Arc` and
/// constructs its own transcript-based implementation loop.
struct SharedComponents {
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    limits: Arc<Limits>,
    max_impl_steps: usize,
    /// Live stream event fan-out (Web UI); `None` disables emission.
    stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Session registry for persistence (M3.4).
    session_registry: Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    /// Data directory for session persistence.
    data_dir: std::path::PathBuf,
}

impl SharedComponents {
    /// Produce a new `Arc<SharedComponents>` cloned from `&self`.
    ///
    /// Clones every inner `Arc` so the result is a fully independent
    /// handle — the caller can move it into a `spawn_blocking` closure.
    #[allow(dead_code)]
    fn to_owned_arc(&self) -> Arc<SharedComponents> {
        Arc::new(SharedComponents {
            llm_caller: Arc::clone(&self.llm_caller),
            tool_executor: Arc::clone(&self.tool_executor),
            limits: Arc::clone(&self.limits),
            max_impl_steps: self.max_impl_steps,
            stream_event_tx: self.stream_event_tx.clone(),
            session_registry: self.session_registry.clone(),
            data_dir: self.data_dir.clone(),
        })
    }
}
/// Send a terminal [`StreamEvent::StreamStatus`] for an implementation session.
///
/// Wire this before every `return` in the implementation loop so the Web
/// UI can transition the session icon from a pulsing "running" state to a
/// terminal state (`completed`, `failed`, or `escalated`).
fn send_terminal_status(
    stream_events: &Option<broadcast::Sender<StreamEvent>>,
    stream_id: &Option<String>,
    result: &StepResult,
) {
    // Auto-persist: transcript.push already saves to disk.
    if let (Some(tx), Some(id)) = (stream_events.as_ref(), stream_id.as_deref()) {
        let status = match result {
            StepResult::Success { description, .. } => StreamEventStatus::Completed {
                summary: description.clone(),
            },
            StepResult::Failure { reason, .. } => StreamEventStatus::Failed {
                reason: reason.clone(),
            },
            StepResult::Escalated { question, .. } => StreamEventStatus::Escalated {
                question: question.clone(),
            },
            StepResult::Continue => {
                iskin_logger::log!(
                    LogLevel::Error,
                    "[orchestrator] StepResult::Continue reached send_terminal_status — bug"
                );
                StreamEventStatus::Failed {
                    reason: "internal: Continue in terminal status".to_string(),
                }
            }
        };
        emit_stream_event(
            Some(tx),
            StreamEvent::StreamStatus {
                stream_id: id.to_string(),
                status,
                state: SessionState::Passive,
            },
        );
    }
}

impl Orchestrator {
    /// Build the orchestrator from pre-wired components.
    ///
    /// # Panics
    ///
    /// Panics if `max_impl_steps` is zero — an implementation session that may take no
    /// steps can never make progress, so construction fails fast (P17)
    /// instead of producing an orchestrator that fails every job.
    pub fn new(components: OrchestratorComponents) -> Self {
        assert!(
            components.max_impl_steps > 0,
            "OrchestratorComponents::max_impl_steps must be at least 1 — \
             a zero step cap means no implementation job can ever run"
        );
        Self { components }
    }

    /// Run all three streams until shutdown.
    ///
    /// Consumes `inbound` user messages and produces one `outbound` response
    /// per inbound message. Returns when the pipeline shuts down cleanly —
    /// after the binary drops the `inbound` sender or the `outbound`
    /// receiver.
    pub async fn run(
        mut self,
        mut inbound: mpsc::Receiver<InboundUserMessage>,
        outbound: mpsc::Sender<OutboundAgentMessage>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::stage_machine::{Stage, StageMachine, StageResult};
        use crate::stages::{Stage0, Stage1, Stage2, Stage3, Stage4, Stage5};
        use tokio::sync::RwLock;

        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let prompts = iskin_prompts::SystemPrompts::defaults();

        // Provide stream event sender
        let stream_event_tx = self.components.stream_event_tx.take();

        // Create an internal channel pair: the orchestrator pulls from the
        // external `inbound` and pushes to the Stage0-internal channel.
        // Stage0 uses `try_recv` so we forward eagerly.
        let (internal_tx, internal_rx) = mpsc::channel::<InboundUserMessage>(64);

        // Stage 0: dialogue — gets the internal receiver for delivery.
        let stage0 = Stage0::new(
            prompts.dialogue.clone(),
            registry.clone(),
            stream_event_tx.clone(),
            internal_rx,
            outbound.clone(),
            self.components.llm_caller.clone(),
        );
        let mut machine = StageMachine::Stage0(stage0);

        loop {
            // Check for incoming user messages from external inbound.
            // Forward to internal channel so Stage0.tick() can try_recv.
            let _msg: Option<InboundUserMessage> = tokio::select! {
                maybe_msg = inbound.recv() => {
                    match maybe_msg {
                        Some(msg) => {
                            // Deliver to Stage0 via internal channel.
                            let session_id = msg.session_id.clone();
                            if internal_tx.send(msg).await.is_err() {
                                // Internal channel closed — stop.
                                break;
                            }
                            // Log delivery.
                            iskin_logger::log!(
                                iskin_logger::Level::Info,
                                "[orchestrator] delivered user message to session '{session_id}'"
                            );
                            None // continue to tick after delivery
                        }
                        None => break, // inbound closed
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => None,
            };

            // Tick the current stage
            match &mut machine {
                StageMachine::Stage0(ref mut s) => match s.tick().await {
                    StageResult::Advance(_n) => {
                        machine = StageMachine::Stage1(Stage1);
                    }
                    StageResult::Running => {}
                },
                StageMachine::Stage1(ref mut s) => {
                    if s.tick().await == StageResult::Advance(2) {
                        machine = StageMachine::Stage2(Stage2);
                    }
                }
                StageMachine::Stage2(ref mut s) => {
                    if s.tick().await == StageResult::Advance(3) {
                        machine = StageMachine::Stage3(Stage3);
                    }
                }
                StageMachine::Stage3(ref mut s) => {
                    if s.tick().await == StageResult::Advance(4) {
                        machine = StageMachine::Stage4(Stage4);
                    }
                }
                StageMachine::Stage4(ref mut s) => {
                    if s.tick().await == StageResult::Advance(5) {
                        machine = StageMachine::Stage5(Stage5);
                    }
                }
                StageMachine::Stage5(ref mut s) => {
                    if s.tick().await == StageResult::Advance(6) {
                        machine = StageMachine::Done;
                    }
                }
                StageMachine::Done => {
                    let _ = outbound
                        .send(OutboundAgentMessage {
                            id: "done".into(),
                            text: "Pipeline complete.".into(),
                            timestamp: Utc::now(),
                        })
                        .await;
                    break;
                }
            }
        }

        Ok(())
    }
}

fn extract_file_paths_from_goal(goal: &str) -> Vec<String> {
    let mut paths = Vec::new();
    // Split on whitespace and common punctuation to isolate tokens.
    for token in
        goal.split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';')
    {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Only consider tokens that look like file paths (contain at least one slash).
        if trimmed.contains('/') && trimmed.len() >= 3 {
            // Remove trailing punctuation that might have been missed by split.
            let cleaned = trimmed.trim_end_matches(['.', ',', ')', ']', '}']);
            if cleaned.contains('/') {
                paths.push(cleaned.to_string());
            }
        }
    }
    paths
}

fn build_impl_pinned(
    goal: &str,
    file_paths: &[String],
    registry: &ToolRegistry,
) -> iskin_types::pinned::PinnedContext {
    let actions_desc = registry.format_for_llm();
    let instructions = render_core_prompt(goal, "(none)", &actions_desc);
    iskin_types::pinned::PinnedContext {
        files: file_paths.to_vec(),
        instructions,
        facts: Vec::new(),
    }
}

struct ImplLoopState {
    /// Mutable state carried between steps of the implementation loop.
    transcript: AutoSaveTranscript,
    feed: FactFeed,
    artifacts: Vec<String>,
    /// Tool registry for 5-stage validation (stages 1-4).
    /// Impl sessions get: read, write, edit, delete, run_command, report_to_main.
    tool_registry: ToolRegistry,
}

/// Build the initial [`ImplLoopState`] from a job and shared components.
///
/// This creates the AutoSaveTranscript (with GOAL, pinned entries, system
/// prompt if present) and FactFeed. The caller then drives the loop
/// one step at a time via [`run_one_impl_step`].
fn build_impl_loop_state(
    llm_caller: &Arc<dyn LlmCaller + Send + Sync>,

    job: &ImplementationJob,

    limits: &Arc<Limits>,
    stream_events: &Option<broadcast::Sender<StreamEvent>>,
    session_registry: &Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: &std::path::Path,
) -> ImplLoopState {
    // Build pinned transcript entries from the pinned context.
    let pinned_entries: Vec<Message> = job
        .pinned
        .as_ref()
        .map(build_pinned_entries)
        .unwrap_or_default();

    let stream_id = job.stream_id.clone().unwrap_or_default();

    let mut transcript = if let Some(ref old_session) = job.resume_from {
        let mut entries: Vec<Message> = old_session.messages.clone();
        let mut next_idx = old_session.next_message_index;

        // Add a resumption marker so the LLM knows this is a continuation.
        entries.push(Message::new(
            next_idx,
            MessageVariant::System {
                text: "--- Resuming previous session ---\nThe session above was suspended because it needed more information.\nThe user's response is below. Continue from where you left off.".to_string(),
            },
        ));
        next_idx += 1;

        // Inject the user's response so the LLM sees it before continuing.
        if let Some(ref user_response) = job.user_response {
            entries.push(Message::new(
                next_idx,
                MessageVariant::User {
                    text: user_response.clone(),
                },
            ));
        }

        AutoSaveTranscript::new(
            Transcript {
                entries,
                pinned: pinned_entries,
            },
            stream_id,
            session_registry.clone(),
            data_dir.to_path_buf(),
            Arc::clone(limits),
            Some(llm_caller.clone()),
        )
    } else {
        AutoSaveTranscript::new(
            Transcript {
                entries: vec![Message::new(
                    0,
                    MessageVariant::System {
                        text: format!("GOAL: {}", job.goal.statement),
                    },
                )],
                pinned: pinned_entries,
            },
            stream_id,
            session_registry.clone(),
            data_dir.to_path_buf(),
            Arc::clone(limits),
            Some(llm_caller.clone()),
        )
    };

    // M1.9: surface system prompt as a regular transcript entry.
    if let Some(pinned_ctx) = &job.pinned {
        if !pinned_ctx.instructions.trim().is_empty() {
            transcript.push(MessageVariant::System {
                text: format!("SYSTEM PROMPT:\n{}", pinned_ctx.instructions.trim()),
            });
        }
    }

    let feed = FactFeed::new(limits.fact_feed_batch_size);

    // Stream is now idle — waiting for its first LLM call.
    if let Some(ref stream_id) = job.stream_id {
        emit_stream_event(
            stream_events.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: stream_id.to_string(),
                status: StreamEventStatus::Waiting,
                state: SessionState::Passive,
            },
        );
    }

    let tool_registry = crate::tools::impl_toolset();

    ImplLoopState {
        transcript,
        feed,
        artifacts: Vec::new(),
        tool_registry,
    }
}

/// M3.6: save a session for later resumption.
/// Saves session using stream_id and transcript directly.
/// Used by run_one_impl_step which doesn't have access to the full ImplementationJob.
fn save_impl_step_session_for_resume(
    stream_id: &Option<String>,
    transcript: &Transcript,
    data_dir: &std::path::Path,
) -> Option<String> {
    let stream_id = stream_id.clone()?;
    let session = Session::from_transcript(&stream_id, transcript);
    if let Err(e) = persist_session_to_disk(&session, data_dir) {
        iskin_logger::log!(
            LogLevel::Warning,
            "failed to save session '{stream_id}' for resume: {e}"
        );
        return Some(stream_id);
    }
    iskin_logger::log!(
        LogLevel::Info,
        "saved session '{stream_id}' for resume ({} messages)",
        session.messages.len()
    );
    Some(stream_id)
}

/// Run ONE iteration of the implementation loop: one LLM call + tool exec.
///
/// Returns [`StepResult::Continue`] when the step completed without reaching
/// a terminal action. The caller (sync loop or async spawn) decides whether
/// to run the next step.
#[allow(clippy::too_many_arguments)]
fn run_one_impl_step(
    state: &mut ImplLoopState,
    llm_caller: &Arc<dyn LlmCaller + Send + Sync>,
    tool_executor: &mut SharedToolExecutor,
    goal_statement: &str,
    stream_id_opt: &Option<String>,
    step: usize,
    max_impl_steps: usize,
    limits: &Arc<Limits>,
    stream_events: &Option<broadcast::Sender<StreamEvent>>,
    data_dir: &std::path::Path,
) -> StepResult {
    // 1. Inject facts (after first iteration).
    if step > 1 {
        let new_facts = state.feed.next_batch(
            &state.transcript.tail(limits.fact_feed_tail_bytes),
            goal_statement,
        );
        if !new_facts.is_empty() {
            let fact_ids: Vec<FactId> = new_facts.iter().map(|f| f.id).collect();
            let _fact_items: Vec<FactItem> = new_facts
                .iter()
                .map(|f| FactItem {
                    fact_id: f.id.0.to_string(),
                    content: f.statement.clone(),
                })
                .collect();
            state
                .transcript
                .push(MessageVariant::Facts { items: _fact_items });
            // auto-persisted by state.transcript.push above
            state.feed.mark_injected(&fact_ids);
        }
    }

    // 2. Build LLM prompt from transcript — structured messages for the API.
    let llm_messages = state.transcript.to_llm_messages();

    // 3. Call LLM — signal active processing.
    if let Some(ref stream_id) = stream_id_opt {
        emit_stream_event(
            stream_events.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: stream_id.to_string(),
                status: StreamEventStatus::Running,
                state: SessionState::Active,
            },
        );
    }
    let request = LlmRequest {
        messages: llm_messages,
        ..LlmRequest::from_prompt(String::new())
    };
    let response = match llm_caller.call(request) {
        Ok(response) => response,
        Err(IskinError::Storage(e)) => {
            iskin_logger::log!(
                LogLevel::Error,
                "[orchestrator::transcript] step {step}: storage failure, aborting: {e}"
            );
            let result = StepResult::Failure {
                description: "implementation session aborted on a storage failure".to_string(),
                reason: e.to_string(),
                recoverable: false,
            };
            send_terminal_status(stream_events, stream_id_opt, &result);
            return result;
        }
        Err(IskinError::Unavailable(e)) => {
            iskin_logger::log!(
                LogLevel::Error,
                "[orchestrator::transcript] step {step}: LLM unavailable, aborting: {e}"
            );
            let result = StepResult::Failure {
                description: "LLM API is unavailable".to_string(),
                reason: e.to_string(),
                recoverable: true,
            };
            send_terminal_status(stream_events, stream_id_opt, &result);
            return result;
        }
        Err(error) => {
            iskin_logger::log!(
                LogLevel::Error,
                "[orchestrator::transcript] step {step} failed: {error}"
            );
            state.transcript.push(MessageVariant::System {
                text: format!("Step {step} failed with error: {error}"),
            });
            // auto-persisted by state.transcript.push above
            return StepResult::Continue;
        }
    };

    // 4. Parse response: thinking + action.
    // Use the API's reasoning_content when available.
    let (thinking_text, transition, tool_name, tool_arguments) =
        match parse_transition(&response.text) {
            Ok(parsed) => (
                response.thinking.clone(),
                parsed.transition,
                parsed.tool_name,
                parsed.tool_arguments,
            ),
            Err(error) => {
                let preview: String = response.text.chars().take(500).collect();
                iskin_logger::log!(
                    LogLevel::Warning,
                    "step {step}: parse error: {error}; raw response: {preview}"
                );
                iskin_logger::log!(
                    LogLevel::Debug,
                    "step {step}: full LLM response: {}",
                    &response.text
                );
                state.transcript.push(MessageVariant::System {
                    text: format!("Step {step}: failed to parse model response: {error}"),
                });
                // Always capture the raw model output in the state.transcript
                // so the saved file is a complete record.
                state.transcript.push(MessageVariant::Tool {
                    text: response.text.clone(),
                });
                // auto-persisted by state.transcript.push above
                return StepResult::Continue;
            }
        };

    let action = &transition.action;

    // 4b. Validate tool call through registry (stages 1-4).
    // Skips validation for legacy non-object action values (empty tool_name).
    if !tool_name.is_empty() {
        if let Err(validation_error) = state.tool_registry.validate(&tool_name, &tool_arguments) {
            iskin_logger::log!(
                LogLevel::Warning,
                "step {step}: tool validation failed at stage {:?}: {}",
                validation_error.stage,
                validation_error.message
            );
            state.transcript.push(MessageVariant::ToolResult {
                tool: tool_name.clone(),
                ok: false,
                output: String::new(),
                error: Some(validation_error.message.clone()),
                should_stop: false,
            });
            // auto-persisted by state.transcript.push above
            return StepResult::Continue;
        }
    }

    // 5. Add model response to transcript — reasoning_content goes into Model variant.
    // This preserves reasoning for multi-turn thinking-mode calls (DeepSeek requirement).
    state.transcript.push(MessageVariant::Model {
        text: response.text.clone(),
        reasoning_content: thinking_text.clone().filter(|t| !t.trim().is_empty()),
    });
    // auto-persisted by state.transcript.push above

    // Also record the parsed action as a separate entry for tool execution.
    state.transcript.push(MessageVariant::ToolCall {
        tool: action_type_name(action).to_string(),
        arguments: serde_json::to_value(action).unwrap_or_default(),
    });
    // Always capture the raw model output for a complete record.
    state.transcript.push(MessageVariant::Tool {
        text: response.text.clone(),
    });

    // Surface thinking to Web UI.
    if let Some(stream_id) = stream_id_opt.as_deref() {
        if let Some(ref thinking) = thinking_text {
            if !thinking.trim().is_empty() {
                emit_stream_event(
                    stream_events.as_ref(),
                    StreamEvent::Thinking {
                        stream_id: stream_id.to_string(),
                        content: thinking.clone(),
                        step: Some(step),
                        state: SessionState::Active,
                    },
                );
            }
        }
        emit_stream_event(
            stream_events.as_ref(),
            StreamEvent::Action {
                stream_id: stream_id.to_string(),
                step,
                action_type: action_type_name(action).to_string(),
                detail: action_summary(action),
                state: SessionState::Active,
            },
        );
    }

    // 6. Execute tool.
    let action_result = match tool_executor.execute(action) {
        Ok(result) => result,
        Err(error) => {
            iskin_logger::log!(
                LogLevel::Error,
                "[orchestrator::transcript] step {step}: tool error: {error}"
            );
            state.transcript.push(MessageVariant::ToolResult {
                tool: action_type_name(action).to_string(),
                ok: false,
                output: String::new(),
                error: Some(error.to_string()),
                should_stop: false,
            });
            // auto-persisted by state.transcript.push above
            return StepResult::Continue;
        }
    };

    // 7. Add tool result to state.transcript.
    let result_summary = action_result.summary();
    let truncated = crate::truncate_chars(&result_summary, RESULT_SUMMARY_MAX_CHARS);
    state.transcript.push(MessageVariant::ToolResult {
        tool: action_type_name(action).to_string(),
        ok: true,
        output: truncated,
        should_stop: false,
        error: None,
    });
    // auto-persisted by state.transcript.push above

    // After every non-terminal action, nudge the LLM to consider
    // stopping. Without this, models loop (8× write, never
    // TaskSolved) because the raw "wrote N bytes" summary carries
    // no completion signal.
    if !matches!(action, Action::ReportToMain { .. }) {
        state.transcript.push(MessageVariant::System { text: "Action succeeded. If the goal is now achieved, call report_to_main with status \"solved\" and a summary. Otherwise continue with the next step.".to_string() });
        // auto-persisted by state.transcript.push above
    }

    // Step complete — go idle until next iteration.
    if let Some(ref stream_id) = stream_id_opt {
        emit_stream_event(
            stream_events.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: stream_id.to_string(),
                status: StreamEventStatus::Waiting,
                state: SessionState::Passive,
            },
        );
    }

    // 8. Check termination.
    match action {
        Action::ReportToMain {
            kind_or_status,
            text: summary,
        } if kind_or_status == "solved" => {
            let result = StepResult::Success {
                description: summary.clone(),
                artifacts: state.artifacts.clone(),
            };
            send_terminal_status(stream_events, stream_id_opt, &result);
            return result;
        }
        Action::ReportToMain {
            kind_or_status,
            text: question,
        } if kind_or_status == "need_info" => {
            // M3.6: save session state so it can be resumed later.
            let session_id = save_impl_step_session_for_resume(
                stream_id_opt,
                state.transcript.inner(),
                data_dir,
            );
            let result = StepResult::Escalated {
                description: format!("Need more information: {question}"),
                question: question.clone(),
                session_id: session_id.clone(),
            };
            send_terminal_status(stream_events, stream_id_opt, &result);
            return result;
        }
        Action::ReportToMain {
            kind_or_status,
            text: reason,
        } if kind_or_status == "failed" => {
            let result = StepResult::Failure {
                description: format!("Task failed: {reason}"),
                reason: reason.clone(),
                recoverable: false,
            };
            send_terminal_status(stream_events, stream_id_opt, &result);
            return result;
        }
        _ => { /* continue */ }
    }

    // Confirmation check.
    if let ActionResult::ConfirmationRequired { ref reason, .. } = action_result {
        let description = format!(
            "Implementation needs confirmation at step {step}: {}",
            action_summary(action)
        );
        let question = format!(
            "IskIn wants to: {}. Reason: {reason}. Allow?",
            action_summary(action)
        );
        let result = StepResult::Escalated {
            description,
            question,
            session_id: stream_id_opt.clone(),
        };
        send_terminal_status(stream_events, stream_id_opt, &result);
        return result;
    }

    if let Action::Write { path, .. } = action {
        state.artifacts.push(path.clone());
    }

    // Step limit check.
    if step >= max_impl_steps {
        let result = StepResult::Failure {
            description: format!("Goal not complete after {max_impl_steps} step(s)"),
            reason: "step limit reached before the LLM reported completion".to_string(),
            recoverable: true,
        };
        send_terminal_status(stream_events, stream_id_opt, &result);
        return result;
    }

    // Step completed without reaching a terminal action — continue.
    StepResult::Continue
}

/// Async self-respawning implementation loop.
///
/// Runs ONE step of the implementation loop via [`run_one_impl_step`] in a
/// `spawn_blocking` call. On [`StepResult::Continue`], re-spawns itself as
/// a new tokio task for the next step. On a terminal result, sends it
/// through `result_tx` and stops.
///
/// This replaces the old model where one `spawn_blocking` task occupied a
/// thread for the entire session lifetime. Now threads are only held during
/// LLM calls (seconds to minutes), not between steps.
#[allow(clippy::too_many_arguments)]
fn spawn_impl_loop(
    mut state: ImplLoopState,
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor_arc: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    goal_statement: String,
    stream_id: Option<String>,
    step: usize,
    max_impl_steps: usize,
    limits: Arc<Limits>,
    stream_events: Option<broadcast::Sender<StreamEvent>>,
    data_dir: std::path::PathBuf,
    result_tx: tokio::sync::oneshot::Sender<StepResult>,
) {
    tokio::spawn(async move {
        let step_result = {
            let llm = Arc::clone(&llm_caller);
            let tool_exec = Arc::clone(&tool_executor_arc);
            let goal = goal_statement.clone();
            let sid = stream_id.clone();
            let s_events = stream_events.clone();
            let d_dir = data_dir.clone();
            let lims = Arc::clone(&limits);

            tokio::task::spawn_blocking(move || {
                let mut tool_executor = SharedToolExecutor { inner: tool_exec };
                let result = run_one_impl_step(
                    &mut state,
                    &llm,
                    &mut tool_executor,
                    &goal,
                    &sid,
                    step,
                    max_impl_steps,
                    &lims,
                    &s_events,
                    &d_dir,
                );
                (result, state)
            })
            .await
            .unwrap()
        };

        let (result, state) = step_result;

        match result {
            StepResult::Continue => {
                spawn_impl_loop(
                    state,
                    llm_caller,
                    tool_executor_arc,
                    goal_statement,
                    stream_id,
                    step + 1,
                    max_impl_steps,
                    limits,
                    stream_events,
                    data_dir,
                    result_tx,
                );
            }
            terminal => {
                result_tx.send(terminal).ok();
            }
        }
    });
}

/// Build pinned transcript entries from a [`iskin_types::PinnedContext`].
fn build_pinned_entries(pinned: &iskin_types::PinnedContext) -> Vec<Message> {
    let mut entries: Vec<Message> = Vec::new();
    let mut idx: u64 = 0;

    if !pinned.instructions.trim().is_empty() {
        entries.push(Message::new(
            idx,
            MessageVariant::System {
                text: format!("Pinned instructions: {}", pinned.instructions.trim()),
            },
        ));
        idx += 1;
    }

    for path in &pinned.files {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                entries.push(Message::new(
                    idx,
                    MessageVariant::System {
                        text: format!("Pinned file '{}':\n{content}", path),
                    },
                ));
            }
            Err(error) => {
                entries.push(Message::new(
                    idx,
                    MessageVariant::System {
                        text: format!("Pinned file '{}': (could not read: {error})", path),
                    },
                ));
            }
        }
        idx += 1;
    }

    entries
}

/// Variant name of an action, for the Web UI `action_type` field.
fn action_type_name(action: &Action) -> &'static str {
    match action {
        Action::Read { .. } => "read",
        Action::Write { .. } => "write",
        Action::Edit { .. } => "edit",
        Action::RunCommand { .. } => "run_command",
        Action::Delete { .. } => "delete",
        Action::ReportToMain { .. } => "report_to_main",
        Action::SendMessage { .. } => "send_message",
        Action::CreatePlan { .. } => "create_plan",
        Action::SpawnImpl { .. } => "spawn_impl",
        Action::Sleep { .. } => "sleep",
    }
}

/// Human-readable one-line summary of an action.
/// Human-readable one-line summary of an action.
fn action_summary(action: &Action) -> String {
    match action {
        Action::Read { path, .. } => format!("read {path}"),
        Action::Write { path, content, .. } => {
            let preview: String = content.chars().take(100).collect();
            if content.len() > 100 {
                format!("write {path}: \"{preview}...\"")
            } else {
                format!("write {path}: \"{preview}\"")
            }
        }
        Action::Edit { path, .. } => format!("edit {path}"),
        Action::RunCommand { command, .. } => format!("run_command `{command}`"),
        Action::Delete { path } => format!("delete {path}"),
        Action::ReportToMain {
            kind_or_status,
            text,
        } => format!("report_to_main({kind_or_status}): {text}"),
        Action::SendMessage { target, text } => {
            let preview: String = text.chars().take(100).collect();
            if text.len() > 100 {
                format!("send_message to {target}: \"{preview}...\"")
            } else {
                format!("send_message to {target}: \"{preview}\"")
            }
        }
        Action::CreatePlan { goal } => format!("create_plan {goal}"),
        Action::SpawnImpl { goal, .. } => format!("spawn_impl {goal}"),
        Action::Sleep { seconds } => format!("sleep({seconds}s)"),
    }
}
/// Maximum characters of compacted messages sent to the LLM for summarization.
/// Keeps the summarization call cheap — the compacted span can be huge.
const COMPACTION_SUMMARY_PROMPT_MAX_CHARS: usize = 4000;

/// Build a summarization prompt from the messages being compacted.
/// Truncates from the front (oldest) to keep the most recent portion
/// within `max_chars`.
fn build_compaction_summary_prompt(compacted_messages: &[Message], max_chars: usize) -> String {
    let history: String = compacted_messages
        .iter()
        .map(|msg| msg.render())
        .collect::<Vec<_>>()
        .join("\n");

    let truncated = if history.len() > max_chars {
        &history[history.len() - max_chars..]
    } else {
        &history
    };

    format!(
        "Summarize the following conversation history into a single concise paragraph. \
         Include: key decisions made, actions taken, outcomes achieved, and any unresolved work.\n\n\
         {truncated}\n\n\
         Summary:"
    )
}

/// Generate compaction summary text via LLM. Falls back to deterministic
/// text on any failure.
fn generate_compaction_summary(
    llm_caller: &Arc<dyn LlmCaller + Send + Sync>,
    session: &Session,
    layout: &CompactionLayout,
) -> String {
    let compacted = &session.messages[..layout.keep_from_idx];
    let prompt = build_compaction_summary_prompt(compacted, COMPACTION_SUMMARY_PROMPT_MAX_CHARS);

    match llm_caller.call(LlmRequest::from_prompt(prompt)) {
        Ok(response) => {
            let text = response.text.trim().to_string();
            if text.is_empty() {
                default_compaction_text(layout)
            } else {
                text
            }
        }
        Err(e) => {
            iskin_logger::log!(
                LogLevel::Warning,
                "LLM compaction summary failed: {e}, using deterministic fallback"
            );
            default_compaction_text(layout)
        }
    }
}

/// Persist a transcript to disk in the session format (`sessions/{id}/`).
///
/// When a `session_registry` is available, the session is also updated
/// in the registry and archived if the result is terminal.
///
/// M3.5: Checks the token budget after each persistence. If the
/// transcript exceeds `max_context_tokens`, triggers compaction — the
/// old file is preserved as immutable history, and a new file with an
/// incremented index is created.
///
/// When `llm_caller` is provided and the compaction goes through the
/// direct (non-registry) path, the compaction summary text is generated
/// by an explicit LLM call with a summarization prompt. Falls back to the
/// deterministic marker on LLM failure.
pub(crate) fn persist_transcript(
    stream_id: &str,
    transcript: &Transcript,
    session_registry: &Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: &std::path::Path,
    limits: &Limits,
    llm_caller: Option<&Arc<dyn LlmCaller + Send + Sync>>,
) {
    // Build a Session from the transcript.
    let mut session = Session::from_transcript(stream_id, transcript);

    // M1: Detect system-prompt change — force compaction when the prompt
    // differs from what was previously stored. Uses try_read() so this
    // function is safe to call from both sync (spawn_blocking) and async
    // (tokio task) contexts.
    let mut force_compact = false;
    if let Some(ref registry) = session_registry {
        if let Ok(registry) = registry.try_read() {
            if let Some(ptr) = registry.get(&session.id) {
                if let Ok(existing) = ptr.try_read() {
                    if !existing.system_prompt.is_empty()
                        && existing.system_prompt != session.system_prompt
                    {
                        iskin_logger::log!(
                            LogLevel::Info,
                            "system prompt changed for '{}', forcing compaction",
                            stream_id,
                        );
                        force_compact = true;
                    }
                    // Preserve system_prompt from the existing session.
                    session.system_prompt = existing.system_prompt.clone();
                }
            }
        }
    }

    // M3.5: Check if compaction is needed and apply it.
    let mut compacted_in_registry = false;
    if force_compact || session_needs_compaction(&session, limits.max_context_tokens) {
        iskin_logger::log!(
            LogLevel::Info,
            "transcript '{}' exceeded token budget ({} > {}), compacting; {} messages → keeping ~{} tokens",
            stream_id,
            session.messages_token_estimate(),
            limits.max_context_tokens,
            session.messages.len(),
            limits.keep_recent_tokens,
        );
        // M4: Use registry compaction when available — updates the in-memory
        // copy atomically so all holders see the compacted version.
        let mut compacted_via_registry = false;
        if let Some(ref registry) = session_registry {
            if let Ok(registry) = registry.try_read() {
                if registry.get(&session.id).is_some() {
                    drop(registry);
                    if let Ok(registry) = session_registry.as_ref().unwrap().try_write() {
                        if registry.compact_sync(&session.id, limits.keep_recent_tokens) {
                            compacted_via_registry = true;
                            compacted_in_registry = true;
                            // Re-read the compacted session for disk persistence.
                            if let Ok(registry) = session_registry.as_ref().unwrap().try_read() {
                                if let Some(ptr) = registry.get(&session.id) {
                                    if let Ok(compacted) = ptr.try_read() {
                                        session = compacted.clone();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if !compacted_via_registry {
            let layout = compute_compaction_layout(&session, limits.keep_recent_tokens);
            let compaction_text = match llm_caller {
                Some(llm) => generate_compaction_summary(llm, &session, &layout),
                None => default_compaction_text(&layout),
            };
            session =
                compact_session_with_text(&session, limits.keep_recent_tokens, compaction_text);
        }
        iskin_logger::log!(
            LogLevel::Info,
            "transcript '{}' compacted: {} messages after compaction, file index now {}",
            stream_id,
            session.messages.len(),
            session.transcript_file_index,
        );
    }

    if let Err(e) = persist_session_to_disk(&session, data_dir) {
        iskin_logger::log!(
            LogLevel::Warning,
            "cannot persist session '{}': {e}",
            stream_id
        );
        return;
    }
    iskin_logger::log!(
        LogLevel::Info,
        "session persisted: {} ({} messages)",
        stream_id,
        transcript.entries.len()
    );

    // Keep the in-memory registry in sync with disk. Skip when compaction
    // was already performed through the registry (compact_sync updated the
    // in-memory copy atomically — another insert would replace the Arc
    // unnecessarily).
    if let Some(registry) = session_registry {
        if !compacted_in_registry {
            let session_id = SessionId(stream_id.to_string());
            if let Ok(mut guard) = registry.try_write() {
                // Only update if the session is already in the registry (don't
                // create new entries here — that's the orchestrator's job).
                if guard.get(&session_id).is_some() {
                    guard.insert(session);
                }
            }
        }
    }
}

/// Current wall-clock time as a Unix timestamp in seconds.
#[allow(dead_code)]
fn current_unix_timestamp() -> iskin_types::Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs() as iskin_types::Timestamp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockLlmCaller, MockToolExecutor};
    use std::sync::Arc;

    /// SharedComponents retains SharedLlmCallerForBox-free construction.
    #[test]
    fn shared_components_constructs() {
        let comps = SharedComponents {
            llm_caller: Arc::new(MockLlmCaller::new("test")),
            tool_executor: Arc::new(std::sync::Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: Arc::new(iskin_types::config::Limits::test_default()),
            max_impl_steps: 4,
            stream_event_tx: None,
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        };
        assert_eq!(comps.max_impl_steps, 4);
    }
}
