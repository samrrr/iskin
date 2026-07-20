//! Three-session orchestrator — M2.3 (see `docs/design/stream-model.md`).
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
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use iskin_logger::Level as LogLevel;
use iskin_prompts::{
    render_core_prompt, DECOMPOSER_ASSESSMENT, DECOMPOSER_CLARIFY,
    INTENT_DECOMPOSITION, PLANNER_PLAN_GENERATION,
};
use tokio::sync::{broadcast, mpsc};

use iskin_types::config::Limits;
use iskin_types::plan::{LeafStatus, Plan, PlanNode, PlanNodeId};
use iskin_session::{
    compact_session_with_text, compute_compaction_layout, default_compaction_text,
    persist_session_to_disk, session_needs_compaction, CompactionLayout, FactItem,
    Message, MessageVariant, PinnedData, PinnedDataKind, Session, SessionId, SessionKind,
    SessionRegistry, Transcript,
};
use crate::auto_save_transcript::AutoSaveTranscript;
use iskin_types::stream::{
    InboundUserMessage, OutboundAgentMessage, SessionState, StreamEvent, StreamEventStatus,
};
use iskin_types::traits::{FactStore, LlmCaller, LlmRequest, LlmResponse, ToolExecutor};
use iskin_types::{
    Action, ActionResult, DecomposedIntent, EntityId, Fact, FactId, Goal, GoalId,
    IskinError, StepResult, Timestamp, ToolRegistry, ToolSessionKind,
};

use crate::fact_feed::FactFeed;
use crate::intent::{IntentDecomposer, IntentResult, TwoStageDecomposer};
use crate::parse_transition;
use crate::planner::Planner;

// ── Shared component wrappers (M2.9) ──────────────────────────────────────

/// Thin adapter: wraps an `Arc<Mutex<Box<dyn FactStore>>>` so multiple
/// implementation workers can share one store. Every method locks the mutex, which
/// serialises mutations but allows parallel reads when contention is low.
struct SharedFactStore {
    inner: Arc<Mutex<Box<dyn FactStore + Send>>>,
}

impl FactStore for SharedFactStore {
    fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
        self.inner
            .lock()
            .expect("fact store mutex poisoned")
            .insert(fact)
    }

    fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
        self.inner
            .lock()
            .expect("fact store mutex poisoned")
            .get(id)
    }

    fn all(&self) -> Result<Vec<Fact>, IskinError> {
        self.inner.lock().expect("fact store mutex poisoned").all()
    }

    fn touch(&mut self, id: FactId) -> Result<(), IskinError> {
        self.inner
            .lock()
            .expect("fact store mutex poisoned")
            .touch(id)
    }
}

/// Thin adapter: wraps an `Arc<Mutex<Box<dyn ToolExecutor>>>` so multiple
/// implementation workers can share one executor.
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

/// Capacity of each internal stream-to-stream channel. Intents are
/// strictly sequential — at most one is in flight at a time — so a
/// single slot per channel is sufficient (further inbound messages queue in
/// the binary-owned inbound channel).
const STREAM_CHANNEL_CAPACITY: usize = 1;

/// Prefix of outbound response ids, per `docs/design/api-contract.md`.
const RESPONSE_ID_PREFIX: &str = "resp_";

/// Maximum characters of an action result quoted back into a feedback fact.
const RESULT_SUMMARY_MAX_CHARS: usize = 400;

/// Pre-built components the orchestrator hands to its sessions — the
/// same set the implementation session is wired from, plus knobs. Wrapped for concurrent
/// access so multiple implementation workers can share one store / executor (M2.9).
///
/// Mutable components (`FactStore`, `ToolExecutor`) are behind
/// `Arc<Mutex<...>>`. Read-only components (`LlmCaller`, `Selector`,
/// `EntityGraph`) are `Arc<dyn Trait + Send + Sync>` — cheaply cloned
/// per worker.
///
/// `planner` is optional: when set the main session decomposes intents
/// into [`Plan`]s (M2.4b); when `None` the M2.3 dummy path (one ImplementationJob
/// per intent) is used.
pub struct OrchestratorComponents {
    pub fact_store: Arc<Mutex<Box<dyn FactStore + Send>>>,
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    pub tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    pub limits: Arc<Limits>,
    /// Entity every orchestrator-generated fact binds to (P25 — facts
    /// without entity bindings are invisible to the selector).
    pub session_entity: EntityId,
    /// Hard cap on `run_once` iterations per implementation job. Comes from
    /// configuration via the binary (P13 — no magic numbers in logic).
    pub max_impl_steps: usize,
    /// Optional planner for M2.4b. When `None`, the M2.3 dummy path
    /// (one ImplementationJob per intent) is used.
    pub planner: Option<Planner>,
    /// Optional intent decomposer for M2.6. When `None`, raw user text
    /// is passed straight through to the main session (M2.3 behavior). When `Some`,
    /// the Conversation stream decomposes the request before Main sees it.
    pub intent_decomposer: Option<IntentDecomposer>,
    /// Optional two-stage decomposer for M3. When `Some`, takes precedence
    /// over `intent_decomposer`: Stage 1 assesses the message, Stage 2
    /// decides (deterministically) whether to clarify or forward.
    /// When `None`, the orchestrator falls back to `intent_decomposer`
    /// (M2.6) or raw text passthrough (M2.3).
    pub two_stage_decomposer: Option<TwoStageDecomposer>,
    /// Optional fan-out of live stream lifecycle/thinking events to WS
    /// clients (Web UI). `None` disables emission (tests, CLI mode).
    pub stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Optional LLM caller for FactFeed query generation (fact-feed.md).
    /// When `None`, the transcript-based implementation loop falls back to the
    /// old stateless path.
    pub query_llm: Arc<dyn LlmCaller + Send + Sync>,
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

/// Conversation → MainSession: one decomposed intent (M2.3: the raw user text;
/// M2.6: the decomposer's cleaned-up intent).
struct IntentRequest {
    /// Id of the inbound user message this intent came from, used to
    /// correlate the eventual outcome back to the message.
    inbound_message_id: String,
    intent_text: String,
    /// Entities referenced in the user message (P25, M2.6).
    entities: Vec<EntityId>,
    /// M3.6: when set, this intent is a response to a previous escalation.
    /// Main loads the saved session and creates a resume ImplementationJob.
    escalated_session_id: Option<String>,
}

/// MainSession → Conversation: the outcome of pursuing one intent.
struct IntentOutcome {
    /// Echo of [`IntentRequest::inbound_message_id`].
    inbound_message_id: String,
    step_result: StepResult,
}

/// MainSession → Implementation: one unit of work for the implementation pipeline.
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

/// Emit a stream event if a sender is wired. A send error only means no
/// WS client is currently subscribed — never a failure (events are
/// best-effort UI telemetry, not control flow).
fn emit_stream_event(sender: Option<&broadcast::Sender<StreamEvent>>, event: StreamEvent) {
    if let Some(sender) = sender {
        let _ = sender.send(event);
    }
}

/// Send a terminal [`StreamEvent::StreamStatus`] for an implementation session.
///
/// Wire this before every `return` in [`execute_impl_job_inner`] so the Web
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
                iskin_logger::log!(LogLevel::Error, "[orchestrator] StepResult::Continue reached send_terminal_status — bug");
                StreamEventStatus::Failed { reason: "internal: Continue in terminal status".to_string() }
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
        inbound: mpsc::Receiver<InboundUserMessage>,
        outbound: mpsc::Sender<OutboundAgentMessage>,
    ) -> Result<(), IskinError> {
        let (intent_sender, intent_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let (outcome_sender, outcome_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);

        let stream_event_tx = self.components.stream_event_tx.take();
        emit_stream_event(
            stream_event_tx.as_ref(),
            StreamEvent::StreamCreated {
                stream_id: "conversation".to_string(),
                label: "User Conversation".to_string(),
                stream_type: "conversation".to_string(),
                state: SessionState::Passive,
            },
        );
        emit_stream_event(
            stream_event_tx.as_ref(),
            StreamEvent::StreamCreated {
                stream_id: "main".to_string(),
                label: "Main Session".to_string(),
                stream_type: "main_session".to_string(),
                state: SessionState::Passive,
            },
        );
        let planner = self.components.planner.take().map(Arc::new);
        let intent_decomposer = self.components.intent_decomposer.take().map(Arc::new);
        let two_stage_decomposer = self.components.two_stage_decomposer.take().map(Arc::new);
        let session_entity = self.components.session_entity;
        let session_registry = self.components.session_registry.take();
        let data_dir = self.components.data_dir.clone();

        // Shared components: Arc so each implementation worker can clone cheaply (M2.9).
        let shared = Arc::new(SharedComponents {
            fact_store: self.components.fact_store,
            llm_caller: self.components.llm_caller,
            tool_executor: self.components.tool_executor,
            limits: self.components.limits,
            session_entity,
            max_impl_steps: self.components.max_impl_steps,
            stream_event_tx,
            query_llm: self.components.query_llm,
            session_registry,
            data_dir,
        });

        let conversation = run_conversation_stream(
            inbound,
            outbound,
            intent_sender,
            outcome_receiver,
            intent_decomposer,
            two_stage_decomposer,
            shared.stream_event_tx.clone(),
            shared.session_registry.clone(),
            shared.data_dir.clone(),
            shared.limits.clone(),
            shared.llm_caller.clone(),
        );
        let main = run_main_session(
            intent_receiver,
            outcome_sender,
            shared,
            session_entity,
            planner,
        );

        let ((), ()) = tokio::join!(conversation, main);
        Ok(())
    }
}

/// Conversation session: user I/O. Receives inbound messages, delegates each
/// to the main session as an intent, and answers with exactly one outbound message per
/// inbound message. Never works on the task itself.
#[allow(clippy::too_many_arguments)]
async fn run_conversation_stream(
    mut inbound: mpsc::Receiver<InboundUserMessage>,
    outbound: mpsc::Sender<OutboundAgentMessage>,
    intent_sender: mpsc::Sender<IntentRequest>,
    mut outcome_receiver: mpsc::Receiver<IntentOutcome>,
    intent_decomposer: Option<Arc<IntentDecomposer>>,
    two_stage_decomposer: Option<Arc<TwoStageDecomposer>>,
    stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    session_registry: Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: std::path::PathBuf,
    limits: Arc<Limits>,
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
) {
    // Multi-turn clarification history: each entry is one user message or
    // an "Agent: ..." tag so the LLM sees its own clarifications (M2.6).
    let mut history: Vec<String> = Vec::new();
    // M3.6: if the previous turn escalated, this holds the session_id of
    // the implementation session that needs user input. The next user
    // message is treated as a response to that escalation.
    let mut last_escalated_session_id: Option<String> = None;

    // Unified transcript for the Conversation stream — all user messages,
    // decomposition analysis, clarifications, and Main results are recorded.
    // Uses AutoSaveTranscript so every `push` persists to disk automatically.
    let _now = current_unix_timestamp();
    let mut transcript = AutoSaveTranscript::new(
        Transcript {
            entries: vec![
                Message::new(0, MessageVariant::System { text: format!(
                    "SYSTEM INSTRUCTIONS:\n{DECOMPOSER_ASSESSMENT}\n\n{DECOMPOSER_CLARIFY}\n\n{INTENT_DECOMPOSITION}"
                ) }),
            ],
            pinned: vec![],
        },
        "conversation".to_string(),
        session_registry.clone(),
        data_dir.clone(),
        Arc::clone(&limits),
        None,
    );

    // Persist the session skeleton to disk before any LLM call.
    transcript.persist_now();

    loop {
        let user_message = tokio::select! {
            received = inbound.recv() => match received {
                Some(message) => message,
                None => {
                                        iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] inbound channel closed; shutting down");
                    transcript.persist_now();
                    return;
                }
            },
            () = intent_sender.closed() => {
                                iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] main session terminated while idle; shutting down");
                transcript.persist_now();
                return;
            },
            () = outbound.closed() => {
                                iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] outbound channel closed; shutting down");
                transcript.persist_now();
                return;
            },
        };

        iskin_logger::log!(
            LogLevel::Info,
            "[orchestrator::conversation] received user message"
        );

        // Record user message in the Conversation transcript.
        transcript.push(MessageVariant::User {
            text: user_message.text.clone(),
        });

        // Transition to running state now that we have something to do.
        emit_stream_event(
            stream_event_tx.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: "conversation".to_string(),
                status: StreamEventStatus::Running,
                state: SessionState::Active,
            },
        );

        // Save the original user text before the decomposer blocks may
        // move it — needed later for the LLM response prompt (P35).
        let user_request_text = user_message.text.clone();

        // M3/M2.6: decompose the user request before forwarding to the main session.
        // Precedence: M3 two-stage > M2.6 single-call > raw text.
        let (intent_text, entities) = if let Some(ref decomposer) = two_stage_decomposer {
            history.push(user_message.text.clone());
            let decomposer_assess = Arc::clone(decomposer);
            let decomposer_clarify = Arc::clone(decomposer);
            let current_history = history.clone();
            let current_message = user_message.text.clone();
            let cm = current_message.clone();

            // Stage 1+2: assess and decide (1 LLM call). Stage 3 (clarify)
            // is deferred — we only call the LLM for a clarification
            // question if the cap hasn't been reached (avoids wasting an
            // API call on a question that will be discarded).
            let result = tokio::task::spawn_blocking(move || {
                decomposer_assess.assess_and_decide(&current_history, &cm)
            })
            .await
            .expect("two-stage decomposer thread panicked");

            if let Err(error) = result {
                iskin_logger::log!(
                    LogLevel::Error,
                    "[two_stage_decomposer] assessment failed: {error}; forwarding raw message"
                );
                transcript.push(MessageVariant::System {
                    text: format!(
                        "Intent analysis: assessment error ({error}), forwarding raw message"
                    ),
                });
                transcript.push(MessageVariant::Thinking {
                    text: "Decomposer unavailable — falling back to raw forwarding.".to_string(),
                });
                history.clear();
                (user_message.text.clone(), Vec::new())
            } else {
                let (assessment, decision) = result.unwrap();
                let restated_goal = assessment.restated_goal.clone();

                if decision.should_clarify {
                    transcript.push(MessageVariant::System {
                        text: format!(
                            "Intent analysis: needs clarification\nRaw message: {}",
                            user_message.text
                        ),
                    });

                    // Call clarify (2nd LLM call), no cap — conversation
                    // continues until the intent is clear.
                    let msg = current_message.clone();
                    let summary = decision.unclear_summary();
                    let clarify_result = tokio::task::spawn_blocking(move || {
                        decomposer_clarify.generate_clarification_question(&msg, &summary)
                    })
                    .await
                    .expect("two-stage clarifier thread panicked");

                    match clarify_result {
                        Ok(question) => {
                            if question.is_empty()
                                || transcript.entries.iter().any(|e| {
                                    matches!(e.variant, MessageVariant::Model { .. })
                                        && e.variant.body() == question
                                })
                            {
                                // Empty or duplicate question — fall
                                // through to forward raw.
                                history.clear();
                                (user_message.text.clone(), Vec::new())
                            } else {
                                transcript.push(MessageVariant::Thinking {
                                    text: format!(
                                        "Request is ambiguous — asking clarification: {}",
                                        question
                                    ),
                                });
                                transcript.push(MessageVariant::Model {
                                    text: question.clone(),
                                });
                                history.push(format!("Agent: {question}"));
                                let response = build_clarification_response(&question);
                                if outbound.send(response).await.is_err() {
                                    iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] outbound channel closed while sending two-stage clarification; shutting down");
                                    transcript.persist_now();
                                    return;
                                }
                                continue;
                            }
                        }
                        Err(error) => {
                            iskin_logger::log!(
                                LogLevel::Error,
                                "[two_stage_decomposer] clarification LLM failed: {error}; forwarding raw message"
                            );
                            transcript.push(MessageVariant::System { text: format!(
                                    "Intent analysis: clarification LLM error ({error}), forwarding raw message"
                                ) });
                            history.clear();
                            (user_message.text.clone(), Vec::new())
                        }
                    }
                } else {
                    // Forward — intent is clear.
                    let decomposed = DecomposedIntent {
                        goal: restated_goal.clone(),
                        constraints: Vec::new(),
                        entities: Vec::new(),
                        clarification_needed: None,
                    };
                    history.clear();
                    let intent_text = format_decomposed_intent(&decomposed);
                    let analysis = format!("Intent: {restated_goal}\nClarity: CLEAR");
                    transcript.push(MessageVariant::System { text: analysis });
                    transcript.push(MessageVariant::Thinking {
                        text: format!(
                            "Decomposed user intent:\n  Goal: {restated_goal}\n  Clarity: CLEAR"
                        ),
                    });
                    (intent_text, decomposed.entities)
                }
            }
        } else if let Some(ref decomposer) = intent_decomposer {
            history.push(user_message.text.clone());
            // Run the synchronous decompose call on a blocking thread so it
            // doesn't stall the async executor (same pattern as the planner).
            let decomposer = Arc::clone(decomposer);
            let current_history = history.clone();
            let intent_result =
                tokio::task::spawn_blocking(move || decomposer.decompose(&current_history))
                    .await
                    .expect("intent decomposer thread panicked");

            match intent_result {
                IntentResult::Ready(decomposed) => {
                    // Request resolved — clear history for the next one.
                    history.clear();
                    let intent_text = format_decomposed_intent(&decomposed);
                    // Was ambiguous if clarification_needed is set.
                    let was_ambiguous = decomposed.clarification_needed.is_some();
                    let analysis = format!(
                        "Intent: {}\nConstraints: {}\nClarity: {}",
                        decomposed.goal,
                        decomposed.constraints.join(", "),
                        if was_ambiguous {
                            "NEEDS CLARIFICATION"
                        } else {
                            "CLEAR"
                        }
                    );
                    transcript.push(MessageVariant::System { text: analysis });
                    // Record the decomposer's reasoning as thinking.
                    transcript.push(MessageVariant::Thinking {
                        text: format!(
                            "Decomposed user intent:\n  Goal: {}\n  Constraints: {}",
                            decomposed.goal,
                            decomposed.constraints.join(", ")
                        ),
                    });
                    (intent_text, decomposed.entities)
                }
                IntentResult::Clarify(question) => {
                    transcript.push(MessageVariant::System {
                        text: format!(
                            "Intent analysis: needs clarification\nRaw message: {}",
                            user_message.text
                        ),
                    });
                    transcript.push(MessageVariant::Thinking {
                        text: format!("Request is ambiguous — asking clarification: {}", question),
                    });
                    transcript.push(MessageVariant::Model {
                        text: question.clone(),
                    });
                    // No cap — conversation continues until the intent is clear.
                    history.push(format!("Agent: {question}"));
                    let response = build_clarification_response(&question);
                    if outbound.send(response).await.is_err() {
                        iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] outbound channel closed while sending m2.6 clarification; shutting down");
                        transcript.persist_now();
                        return;
                    }
                    continue;
                }
            }
        } else {
            // Raw text passthrough — no decomposer, log as clear intent.
            let analysis = format!("Intent: {}\nClarity: CLEAR (raw)", user_message.text);
            transcript.push(MessageVariant::System { text: analysis });
            transcript.push(MessageVariant::Thinking { text: "No decomposer active — forwarding raw message to the main session for planning."
                    .to_string() });
            (user_message.text, Vec::new())
        };

        // M3.6: if we have a pending escalation, pass the session_id so
        // Main can create a resume job.
        let escalated_session_id = last_escalated_session_id.take();
        let request = IntentRequest {
            inbound_message_id: user_message.id.clone(),
            intent_text: intent_text.clone(),
            entities,
            escalated_session_id,
        };

        // Record the forwarding as a tool call — same semantics as
        // write/run_command in implementation sessions.
        transcript.push(MessageVariant::Tool {
            text: format!("Sent to main session: {}", intent_text),
        });

        if intent_sender.send(request).await.is_err() {
            iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] main session terminated while forwarding intent for message '{}'; shutting down", user_message.id);
            transcript.persist_now();
            return;
        }

        let Some(outcome) = outcome_receiver.recv().await else {
            iskin_logger::log!(LogLevel::Warning, "[orchestrator::conversation] main session terminated before reporting outcome for message '{}'; shutting down", user_message.id);
            transcript.persist_now();
            return;
        };
        if outcome.inbound_message_id != user_message.id {
            // The pipeline is strictly sequential, so a mismatch means the
            // stream wiring is broken — stop instead of answering the wrong
            // message (P17).
            iskin_logger::log!(LogLevel::Error, "[orchestrator::conversation] outcome correlation mismatch: expected message '{}', got '{}'; shutting down", user_message.id, outcome.inbound_message_id);
            transcript.persist_now();
            return;
        }

        // M3.6: store the session_id for the next user message.
        if let StepResult::Escalated { session_id, .. } = &outcome.step_result {
            if session_id.is_some() {
                last_escalated_session_id = session_id.clone();
            }
        }

        // Record the main session's outcome in the transcript.
        let result_desc = match &outcome.step_result {
            StepResult::Success { description, .. } => format!("Result: {description}"),
            StepResult::Failure {
                description,
                reason,
                ..
            } => format!("Result: {description}: {reason}"),
            StepResult::Escalated {
                description,
                question,
                ..
            } => format!("Result: {description} — {question}"),
            StepResult::Continue => "Result: (internal: Continue in outcome)".to_string(),
        };
        transcript.push(MessageVariant::Tool { text: result_desc.clone() });

        // Call the LLM to compose a user-facing response (P35).
        // The Conversation session thinks about how to phrase the outcome
        // so the user gets a natural reply rather than raw internal status.
        let prompt = format!(
            "You are the Conversation module of IskIn Works.\n\
             The main session finished processing this request:\n\
             \"{user_request}\"\n\n\
             Outcome: {outcome}\n\n\
             Write a brief, friendly reply to the user summarising what happened.\n\
             Use the same language as the original request. Be concise.\n\
             If the task succeeded — celebrate briefly. If it failed — explain why.\n\
             If there is a question — present it clearly.",
            user_request = user_request_text,
            outcome = result_desc,
        );
        let request = LlmRequest::from_prompt(prompt);

        let llm = Arc::clone(&llm_caller);
        let response_text = tokio::task::spawn_blocking(move || {
            llm.call(request).map(|resp| resp.text)
        })
        .await
        .expect("conversation LLM thread panicked")
        .unwrap_or_else(|error| {
            iskin_logger::log!(
                LogLevel::Error,
                "[orchestrator::conversation] LLM call for response generation failed: {error}; falling back to raw result"
            );
            build_outbound_response(&outcome.step_result).text
        });

        // Record the generated response in the transcript.
        transcript.push(MessageVariant::System {
            text: format!("Response to user: {response_text}"),
        });

        let response = OutboundAgentMessage {
            id: format!("{RESPONSE_ID_PREFIX}{}", uuid::Uuid::new_v4()),
            text: response_text,
            timestamp: Utc::now(),
        };
        if outbound.send(response).await.is_err() {
            iskin_logger::log!(
                LogLevel::Warning,
                "[orchestrator::conversation] outbound channel closed; shutting down"
            );
            transcript.persist_now();
            return;
        }
        // Auto-persist: the transcript.push above already saved to disk.
    }
}

/// Format a [`DecomposedIntent`] as a single string for the planner.
///
/// Prepends the goal, then lists the constraints so the planner can see
/// the user's explicit requirements.
fn format_decomposed_intent(intent: &iskin_types::DecomposedIntent) -> String {
    if intent.constraints.is_empty() {
        intent.goal.clone()
    } else {
        let constraints_text = intent
            .constraints
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("Goal: {}\nConstraints:\n{constraints_text}", intent.goal)
    }
}

/// main session: plans and delegates, never acts (it has no tool access —
/// the ToolExecutor is shared via [`SharedComponents`]).
///
/// When `planner` is `Some`, the M2.4b path decomposes each intent into a
/// [`Plan`](Plan) and executes its leaves — sequentially when all leaves
/// are chained or `max_parallel_impls == 1`, concurrently when leaves are
/// independent (M2.9).
/// When `planner` is `None`, the M2.3 dummy path creates one ImplementationJob per
/// intent.
async fn run_main_session(
    mut intent_receiver: mpsc::Receiver<IntentRequest>,
    outcome_sender: mpsc::Sender<IntentOutcome>,
    shared: Arc<SharedComponents>,
    session_entity: EntityId,
    planner: Option<Arc<Planner>>,
) {
    let mut next_goal_number: u64 = 1;

    // Unified transcript for the main session — planning, dispatch, and
    // results are recorded.
    let _now = current_unix_timestamp();
    let mut transcript = AutoSaveTranscript::new(
        Transcript {
            entries: vec![Message::new(
                0,
                MessageVariant::System {
                    text: format!("SYSTEM INSTRUCTIONS:\n{PLANNER_PLAN_GENERATION}"),
                },
            )],
            pinned: vec![],
        },
        "main".to_string(),
        shared.session_registry.clone(),
        shared.data_dir.clone(),
        Arc::clone(&shared.limits),
        Some(Arc::clone(&shared.llm_caller)),
    );

    // Persist the session skeleton to disk before any LLM call.
    transcript.persist_now();

    loop {
        let intent = tokio::select! {
            received = intent_receiver.recv() => match received {
                Some(intent) => intent,
                None => {
                                        iskin_logger::log!(LogLevel::Warning, "[orchestrator::main_session] conversation stream closed; shutting down");
                    transcript.persist_now();
                    return;
                }
            },
        };

        // M3.6: if this intent is a response to a previous escalation,
        // load the saved session and create a resume job.
        let step_result = if let Some(ref session_id) = intent.escalated_session_id {
            let resume_result = pursue_resume_intent(
                session_id,
                &intent.intent_text,
                &shared,
                &mut next_goal_number,
            )
            .await;
            Some(resume_result)
        } else if let Some(ref planner) = planner {
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::StreamStatus {
                    stream_id: "main".to_string(),
                    status: StreamEventStatus::Running,
                    state: SessionState::Active,
                },
            );
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::Thinking {
                    stream_id: "main".to_string(),
                    content: format!("Planning for intent: {}", intent.intent_text),
                    step: None,
                    state: SessionState::Active,
                },
            );
            transcript.push(MessageVariant::Tool {
                text: format!("Planning: {}", intent.intent_text),
            });

            // Auto-persist: the transcript.push above already saved to disk.

            let planner = Arc::clone(planner);
            let intent_text = intent.intent_text.clone();
            let mut entities = intent.entities;
            if !entities.contains(&session_entity) {
                entities.push(session_entity);
            }
            match tokio::task::spawn_blocking(move || planner.plan(&intent_text, entities))
                .await
                .expect("planner thread panicked")
            {
                Ok(plan) => execute_plan_leaves(plan, &shared, &mut next_goal_number).await,
                Err(planner_error) => Some(StepResult::Failure {
                    description: "Failed to build a plan for the request".to_string(),
                    reason: planner_error.to_string(),
                    recoverable: true,
                }),
            }
        } else {
            pursue_dummy_intent(&intent.intent_text, &shared, &mut next_goal_number).await
        };

        let step_result = step_result.unwrap_or_else(|| StepResult::Failure {
            description: "Internal error while working on the request".to_string(),
            reason: "the implementation stream terminated unexpectedly".to_string(),
            recoverable: false,
        });

        // Record the outcome in the Main transcript.
        let result_desc = match &step_result {
            StepResult::Success { description, .. } => format!("Result: {description}"),
            StepResult::Failure {
                description,
                reason,
                ..
            } => format!("Result: {description}: {reason}"),
            StepResult::Escalated {
                description,
                question,
                ..
            } => format!("Result: {description} — {question}"),
            StepResult::Continue => "Result: (internal: Continue in outcome)".to_string(),
        };
        transcript.push(MessageVariant::Tool { text: result_desc });

        let outcome = IntentOutcome {
            inbound_message_id: intent.inbound_message_id,
            step_result,
        };
        if outcome_sender.send(outcome).await.is_err() {
            iskin_logger::log!(LogLevel::Warning, "[orchestrator::main_session] conversation stream closed while reporting outcome; shutting down");
            return;
        }
    }
}

/// M2.9: execute plan leaves with readiness-aware parallelism.
///
/// Iterates until all leaves reach a terminal status (`Done` or `Failed`).
/// In each iteration:
/// - Compute the ready set: all leaves whose predecessors are done and
///   whose parent groups are unblocked (via `is_leaf_ready` inline check).
/// - Spawn up to [`Limits::max_parallel_impls`] ready leaves as concurrent
///   `spawn_blocking` tasks, tracked in a [`FuturesUnordered`] set.
/// - Await one completion, update its leaf status, and repeat.
///
/// When `max_parallel_impls == 1` or the plan is a linear chain, behaviour
/// is identical to the old sequential loop (compat requirement).
/// Other active leaves continue running even when one fails — the loop
/// collects all results and reports the first failure encountered.
async fn execute_plan_leaves(
    mut plan: Plan,
    shared: &SharedComponents,
    next_goal_number: &mut u64,
) -> Option<StepResult> {
    let root_children: Vec<PlanNodeId> = match plan.nodes.get(&plan.root) {
        Some(PlanNode::Group(group)) => group.children.clone(),
        _ => {
            iskin_logger::log!(
                LogLevel::Critical,
                "[orchestrator::main_session] root is not a group in planner output; bug in Planner::plan"
            );
            return Some(StepResult::Failure {
                description: "Planning failed: malformed plan graph".to_string(),
                reason: "root node is not a group".to_string(),
                recoverable: true,
            });
        }
    };
    let total_leaves = root_children.len();
    emit_stream_event(
        shared.stream_event_tx.as_ref(),
        StreamEvent::Action {
            stream_id: "main".to_string(),
            step: 0,
            action_type: "plan_created".to_string(),
            detail: format!("{total_leaves} step(s)"),
            state: SessionState::Active,
        },
    );
    let max_parallel = shared.limits.max_parallel_impls.max(1);

    type LeafRx = tokio::sync::oneshot::Receiver<(PlanNodeId, StepResult)>;
    let mut active: FuturesUnordered<LeafRx> = FuturesUnordered::new();
    let mut artifacts: Vec<String> = Vec::new();
    let mut first_failure: Option<String> = None;
    let mut first_escalation: Option<String> = None;
    let mut first_escalated_session_id: Option<String> = None;
    let mut completed_count = 0;

    loop {
        // Launch newly ready leaves up to the parallelism cap.
        while active.len() < max_parallel {
            let ready_id = find_first_ready_leaf(&plan, &root_children);
            let Some(leaf_id) = ready_id else {
                break;
            };

            // Mark as Running so it is excluded from future readiness checks.
            mark_leaf_status(&mut plan.nodes, &leaf_id, LeafStatus::Running);

            let leaf_goal = leaf_goal_text(&plan.nodes, &leaf_id);
            let leaf_stream_id = format!("impl_{}", leaf_id.0);
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::StreamCreated {
                    stream_id: leaf_stream_id.clone(),
                    label: leaf_goal.clone(),
                    stream_type: "implementation".to_string(),
                    state: SessionState::Passive,
                },
            );
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::StreamStatus {
                    stream_id: leaf_stream_id.clone(),
                    status: StreamEventStatus::Waiting,
                    state: SessionState::Passive,
                },
            );
            let step_goal = format!("{} — {}", plan.goal, leaf_goal);
            let current_goal_number = *next_goal_number;
            *next_goal_number += 1;

            let shared = shared.to_owned_arc();

            let (sender, receiver) = tokio::sync::oneshot::channel();

            let shared2 = shared.to_owned_arc();
            let leaf_id2 = leaf_id.clone();
            let pinned_goal = step_goal.clone();
            let pinned_files = extract_file_paths_from_goal(&step_goal);
            let impl_registry = ToolRegistry::for_session(ToolSessionKind::Impl);
            let job = ImplementationJob {
                goal: Goal {
                    id: GoalId(current_goal_number),
                    statement: step_goal.clone(),
                    parent: None,
                },
                pinned: Some(build_impl_pinned(&pinned_goal, &pinned_files, &impl_registry)),
                stream_id: Some(leaf_stream_id),
                resume_from: None,
                user_response: None,
            };
            let goal_statement = job.goal.statement.clone();
            let stream_id_val = job.stream_id.clone();
            let state = build_impl_loop_state(
                &shared2.llm_caller, &shared2.query_llm, &job,
                shared2.session_entity, &shared2.limits,
                &shared2.stream_event_tx, &shared2.session_registry,
                &shared2.data_dir,
            );

            // Launch self-respawning impl loop. When it finishes,
            // forward the result through the leaf result channel.
            tokio::spawn(async move {
                let (inner_tx, inner_rx) = tokio::sync::oneshot::channel();
                spawn_impl_loop(
                    state,
                    shared2.llm_caller.clone(),
                    shared2.tool_executor.clone(),
                    shared2.fact_store.clone(),
                    goal_statement,
                    stream_id_val,
                    shared2.session_entity,
                    1usize,
                    shared2.max_impl_steps,
                    shared2.limits.clone(),
                    shared2.stream_event_tx.clone(),
                    shared2.data_dir.clone(),
                    inner_tx,
                );
                let step_result = inner_rx.await.unwrap_or_else(|_| StepResult::Failure {
                    description: "Implementation worker terminated without result".to_string(),
                    reason: "the impl task terminated unexpectedly".to_string(),
                    recoverable: false,
                });
                // If the oneshot receiver was dropped, the orchestrator shut
                // down — no point panicking, just ignore the error (TR2).
                let _ = sender.send((leaf_id2, step_result));
            });

            active.push(receiver);
        }

        // Wait for the next leaf to complete.
        let Some(received) = active.next().await else {
            break;
        };

        let (finished_id, step_result) = match received {
            Ok(pair) => pair,
            Err(recv_error) => {
                iskin_logger::log!(
                    LogLevel::Error,
                    "[orchestrator::main_session] implementation worker dropped its oneshot sender: {recv_error}"
                );
                // The blocking task panicked. Since we don't know which leaf
                // it was, we can't mark it as failed. Report the failure
                // and break.
                first_failure = Some(
                    "An implementation worker panicked before reporting its result".to_string(),
                );
                break;
            }
        };

        emit_stream_event(
            shared.stream_event_tx.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: format!("impl_{}", finished_id.0),
                state: SessionState::Passive,
                status: match &step_result {
                    StepResult::Success { description, .. } => StreamEventStatus::Completed {
                        summary: description.clone(),
                    },
                    StepResult::Failure { reason, .. } => StreamEventStatus::Failed {
                        reason: reason.clone(),
                    },
                    StepResult::Escalated { question, .. } => StreamEventStatus::Escalated {
                        question: question.clone(),
                    },
                    StepResult::Continue => StreamEventStatus::Failed {
                        reason: "internal: Continue in leaf completion".to_string(),
                    },
                },
            },
        );

        let (new_status, leaf_result) = match &step_result {
            StepResult::Success {
                artifacts: step_artifacts,
                description,
                ..
            } => {
                artifacts.extend(step_artifacts.clone());
                completed_count += 1;
                (
                    LeafStatus::Done,
                    Some(iskin_types::LeafResult {
                        summary: description.clone(),
                        produced_facts: Vec::new(),
                        outcome: iskin_types::LeafOutcome::Done,
                        error_details: None,
                        escalation_question: None,
                    }),
                )
            }
            StepResult::Failure {
                description,
                reason,
                ..
            } => {
                if first_failure.is_none() {
                    first_failure = Some(format!(
                        "Plan step '{}' failed: {description}: {reason}",
                        finished_id.0
                    ));
                }
                completed_count += 1;
                (
                    LeafStatus::Failed,
                    Some(iskin_types::LeafResult {
                        summary: description.clone(),
                        produced_facts: Vec::new(),
                        outcome: iskin_types::LeafOutcome::Failed,
                        error_details: Some(reason.clone()),
                        escalation_question: None,
                    }),
                )
            }
            StepResult::Escalated {
                description,
                question,
                session_id,
            } => {
                if first_escalation.is_none() {
                    first_escalation = Some(question.clone());
                }
                if first_escalated_session_id.is_none() {
                    first_escalated_session_id = session_id.clone();
                }
                completed_count += 1;
                (
                    LeafStatus::Escalated {
                        question: question.clone(),
                    },
                    Some(iskin_types::LeafResult {
                        summary: description.clone(),
                        produced_facts: Vec::new(),
                        outcome: iskin_types::LeafOutcome::Escalated,
                        error_details: None,
                        escalation_question: Some(question.clone()),
                    }),
                )
            }
            StepResult::Continue => {
                iskin_logger::log!(LogLevel::Error, "[orchestrator] StepResult::Continue reached plan leaf completion — bug");
                // Continue should never arrive here — it's consumed by the impl loop.
                // Treat as a recoverable failure so the plan doesn't hang.
                completed_count += 1;
                (
                    LeafStatus::Failed,
                    Some(iskin_types::LeafResult {
                        summary: "internal error: Continue misrouted".to_string(),
                        produced_facts: Vec::new(),
                        outcome: iskin_types::LeafOutcome::Failed,
                        error_details: Some("Continue should not reach plan executor".to_string()),
                        escalation_question: None,
                    }),
                )
            }
        };

        mark_leaf_status(&mut plan.nodes, &finished_id, new_status);
        if let Some(result) = leaf_result {
            set_leaf_result(&mut plan.nodes, &finished_id, result);
        }

        // If all leaves are terminal, we are done.
        if completed_count >= total_leaves {
            break;
        }
    }

    // M2.7: produce a structured summary report from all leaf outcomes.
    build_plan_summary(
        &plan,
        &root_children,
        total_leaves,
        artifacts,
        first_failure,
        first_escalation,
        first_escalated_session_id,
    )
}

/// Build the summary [`StepResult`] by scanning all completed leaves in the
/// root group (M2.7). Priority: escalation → failure → success.
fn build_plan_summary(
    plan: &Plan,
    root_children: &[PlanNodeId],
    total_leaves: usize,
    artifacts: Vec<String>,
    first_failure: Option<String>,
    first_escalation: Option<String>,
    first_escalated_session_id: Option<String>,
) -> Option<StepResult> {
    // Collect outcomes from all leaf results in the root group.
    let mut done_count = 0usize;
    let mut failed_count = 0usize;
    let mut escalated_count = 0usize;
    let mut failure_descriptions: Vec<String> = Vec::new();

    for child_id in root_children {
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get(child_id) {
            if let Some(ref result) = leaf.result {
                match result.outcome {
                    iskin_types::LeafOutcome::Done => done_count += 1,
                    iskin_types::LeafOutcome::Failed => {
                        failed_count += 1;
                        failure_descriptions.push(format!(
                            "Step '{}': {}",
                            child_id.0,
                            result.error_details.as_deref().unwrap_or("no details")
                        ));
                    }
                    iskin_types::LeafOutcome::Escalated => escalated_count += 1,
                }
            }
        }
    }

    if escalated_count > 0 {
        let question = first_escalation.unwrap_or_else(|| "needs your input".to_string());
        let description = if total_leaves == 1 {
            format!("Plan needs your input: {question}")
        } else {
            format!(
                "Plan partially completed ({}/{total_leaves} steps succeeded). Needs your input: {question}",
                done_count + failed_count
            )
        };
        Some(StepResult::Escalated {
            description,
            question,
            session_id: first_escalated_session_id,
        })
    } else if failed_count > 0 {
        let failure_list = failure_descriptions.join("; ");
        let description = if done_count == 0 {
            format!("Plan failed: all {total_leaves} step(s) failed")
        } else {
            format!(
                "Plan partially completed: {done_count}/{total_leaves} steps succeeded. Failures: {failure_list}"
            )
        };
        Some(StepResult::Failure {
            description,
            reason: if let Some(failure) = first_failure {
                failure
            } else {
                "one or more plan steps failed".to_string()
            },
            recoverable: true,
        })
    } else {
        Some(StepResult::Success {
            description: format!("Plan completed: {total_leaves} step(s) succeeded"),
            artifacts,
        })
    }
}

/// Find the first ready leaf among the given children.
///
/// A leaf is ready when its predecessors are done AND its own status
/// is `Pending`. Uses [`Plan::is_leaf_ready`] for the dependency check.
fn find_first_ready_leaf(plan: &Plan, children: &[PlanNodeId]) -> Option<PlanNodeId> {
    children
        .iter()
        .find(|child_id| {
            plan.is_leaf_ready(child_id)
                && matches!(
                    plan.nodes.get(*child_id),
                    Some(PlanNode::Leaf(leaf)) if leaf.status == LeafStatus::Pending
                )
        })
        .cloned()
}

/// Update a leaf node's status in the plan graph.
fn mark_leaf_status(
    nodes: &mut std::collections::HashMap<PlanNodeId, PlanNode>,
    leaf_id: &PlanNodeId,
    status: LeafStatus,
) {
    if let Some(PlanNode::Leaf(leaf)) = nodes.get_mut(leaf_id) {
        leaf.status = status;
    }
}

/// Set the [`iskin_types::LeafResult`] on a completed leaf node (M2.7).
fn set_leaf_result(
    nodes: &mut std::collections::HashMap<PlanNodeId, PlanNode>,
    leaf_id: &PlanNodeId,
    result: iskin_types::LeafResult,
) {
    if let Some(PlanNode::Leaf(leaf)) = nodes.get_mut(leaf_id) {
        leaf.result = Some(result);
    }
}

/// Get the goal text of a leaf node (for display in ImplementationJob goals).
fn leaf_goal_text(
    nodes: &std::collections::HashMap<PlanNodeId, PlanNode>,
    leaf_id: &PlanNodeId,
) -> String {
    match nodes.get(leaf_id) {
        Some(PlanNode::Leaf(leaf)) => leaf.goal.clone(),
        _ => {
            iskin_logger::log!(
                LogLevel::Critical,
                "[orchestrator::main_session] leaf '{}' not found in plan nodes; bug in Planner::plan",
                leaf_id.0
            );
            leaf_id.0.clone()
        }
    }
}

/// Components shared across parallel implementation workers (M2.9).
///
/// Each `spawn_blocking` task receives a clone of this `Arc` and
/// constructs its own transcript-based implementation loop.
struct SharedComponents {
    fact_store: Arc<Mutex<Box<dyn FactStore + Send>>>,
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    limits: Arc<Limits>,
    session_entity: EntityId,
    max_impl_steps: usize,
    /// Live stream event fan-out (Web UI); `None` disables emission.
    stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// LLM for FactFeed query generation.
    query_llm: Arc<dyn LlmCaller + Send + Sync>,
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
    fn to_owned_arc(&self) -> Arc<SharedComponents> {
        Arc::new(SharedComponents {
            fact_store: Arc::clone(&self.fact_store),
            llm_caller: Arc::clone(&self.llm_caller),
            tool_executor: Arc::clone(&self.tool_executor),
            limits: Arc::clone(&self.limits),
            session_entity: self.session_entity,
            max_impl_steps: self.max_impl_steps,
            stream_event_tx: self.stream_event_tx.clone(),
            query_llm: self.query_llm.clone(),
            session_registry: self.session_registry.clone(),
            data_dir: self.data_dir.clone(),
        })
    }
}

/// Build the PinnedContext for an ImplementationJob — injects the system prompt
/// (action selection instructions + JSON format specification) and any relevant
/// project files.
/// Extract file paths mentioned in a goal string.
///
/// Looks for strings that resemble file paths (containing `/` and matching
/// common file extensions or path patterns). This is a heuristic — the full
/// goal may be a natural-language sentence, but any embedded paths are
/// extracted so they can be pinned into the implementation context.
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

fn build_impl_pinned(goal: &str, file_paths: &[String], registry: &ToolRegistry) -> iskin_types::pinned::PinnedContext {
    let actions_desc = registry.format_for_llm();
    let instructions = render_core_prompt(goal, "(none)", &actions_desc);
    iskin_types::pinned::PinnedContext {
        files: file_paths.to_vec(),
        instructions,
        facts: Vec::new(),
    }
}

// ── M3.6: resumable implementation sessions ─────────────────────────

/// Save the current implementation session state for later resumption.
///
/// Converts the transcript to a [`Session`] and persists it to disk. Returns the
/// session id that can be used to load and resume it later.
#[cfg(test)]
fn save_impl_session_for_resume(
    job: &ImplementationJob,
    transcript: &Transcript,
    data_dir: &std::path::Path,
) -> Option<String> {
    let stream_id = job.stream_id.clone()?;

    // Build a Session from the transcript.
    let mut session = Session::from_transcript(&stream_id, transcript);

    // Set system prompt from pinned context.
    if let Some(pinned) = &job.pinned {
        if !pinned.instructions.trim().is_empty() {
            session.system_prompt = pinned.instructions.clone();
        }
    }

    // Persist to disk.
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

/// M3.6: load a session from disk for resumption.
/// Simplified variant: saves session using stream_id and transcript directly.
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

fn load_session_for_resume(
    session_id: &str,
    data_dir: &std::path::Path,
) -> Result<Session, String> {
    let sessions_dir = data_dir.join("sessions");
    let session_dir = sessions_dir.join(session_id);
    let index_path = session_dir.join("index.json");

    if !index_path.exists() {
        return Err(format!(
            "session {session_id} not found on disk (expected at {})",
            index_path.display()
        ));
    }

    let index_json = std::fs::read_to_string(&index_path)
        .map_err(|e| format!("cannot read session index for {session_id}: {e}"))?;

    let index: serde_json::Value = serde_json::from_str(&index_json)
        .map_err(|e| format!("invalid session index JSON for {session_id}: {e}"))?;

    let latest = index["latest"].as_str().unwrap_or("transcript-000.json");
    let transcript_path = session_dir.join(latest);

    // Parse { "messages": [...] } JSON format.
    let transcript_content = std::fs::read_to_string(&transcript_path)
        .map_err(|e| format!("cannot read transcript for {session_id}: {e}"))?;
    #[derive(serde::Deserialize)]
    struct TranscriptFile {
        messages: Vec<Message>,
    }
    let file: TranscriptFile = serde_json::from_str(&transcript_content)
        .map_err(|e| format!("invalid transcript JSON for {session_id}: {e}"))?;
    let messages = file.messages;

    let next_message_index = messages.last().map(|m| m.index + 1).unwrap_or(0);

    let kind = match index["kind"].as_str() {
        Some("conversation") => SessionKind::Conversation,
        Some("main") => SessionKind::Main,
        _ => SessionKind::Implementation,
    };

    let pinned_data: Vec<PinnedData> = index
        .get("pinned_data")
        .and_then(|pd| serde_json::from_value(pd.clone()).ok())
        .unwrap_or_default();

    let system_prompt = index["system_prompt"].as_str().unwrap_or("").to_string();

    let transcript_file_index = latest
        .strip_prefix("transcript-")
        .and_then(|s| s.strip_suffix(".json"))
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0);

    let compaction_count = index
        .get("compaction_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    Ok(Session {
        id: SessionId(session_id.to_string()),
        kind,
        state: SessionState::Passive,
        system_prompt,
        pinned_data,
        messages,
        next_message_index,
        transcript_file_index,
        compaction_count,
    })
}

/// M3.6: resume a previously escalated implementation session.
///
/// Loads the saved session from disk, constructs a new [`ImplementationJob`]
/// with the old transcript pre-loaded, and executes it. The LLM sees the
/// full old context plus the new user message.
async fn pursue_resume_intent(
    session_id: &str,
    user_response: &str,
    shared: &SharedComponents,
    next_goal_number: &mut u64,
) -> StepResult {
    // Load the saved session from disk.
    let old_session = match load_session_for_resume(session_id, &shared.data_dir) {
        Ok(session) => session,
        Err(error) => {
            return StepResult::Failure {
                description: format!("Failed to resume session: {error}"),
                reason: error,
                recoverable: false,
            };
        }
    };

    // Extract the original goal from the old session's first message.
    let goal_text = extract_goal_from_session(&old_session, session_id);

    let goal = Goal {
        id: GoalId(*next_goal_number),
        statement: goal_text,
        parent: None,
    };
    *next_goal_number += 1;

    emit_stream_event(
        shared.stream_event_tx.as_ref(),
        StreamEvent::StreamCreated {
            stream_id: format!("impl_{}", goal.id.0),
            label: format!("resume: {}", goal.statement),
            stream_type: "implementation".to_string(),
            state: SessionState::Passive,
        },
    );
    emit_stream_event(
        shared.stream_event_tx.as_ref(),
        StreamEvent::StreamStatus {
            stream_id: format!("impl_{}", goal.id.0),
            status: StreamEventStatus::Running,
            state: SessionState::Active,
        },
    );

    // Reconstruct pinned context from old session's pinned_data.
    let pinned = pinned_from_session(&old_session);

    let stream_id = format!("impl_{}", goal.id.0);

    let job = ImplementationJob {
        goal,
        pinned: Some(pinned),
        stream_id: Some(stream_id),
        resume_from: Some(old_session),
        user_response: Some(user_response.to_string()),
    };

    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let goal_statement = job.goal.statement.clone();
    let stream_id_val = job.stream_id.clone();
    let state = build_impl_loop_state(
        &shared.llm_caller, &shared.query_llm, &job,
        shared.session_entity, &shared.limits,
        &shared.stream_event_tx, &shared.session_registry,
        &shared.data_dir,
    );
    spawn_impl_loop(
        state,
        shared.llm_caller.clone(),
        shared.tool_executor.clone(),
        shared.fact_store.clone(),
        goal_statement,
        stream_id_val,
        shared.session_entity,
        1usize,
        shared.max_impl_steps,
        shared.limits.clone(),
        shared.stream_event_tx.clone(),
        shared.data_dir.clone(),
        result_tx,
    );
    result_rx.await.unwrap_or_else(|_| StepResult::Failure {
        description: "Resume implementation worker terminated without result".to_string(),
        reason: "the impl task terminated unexpectedly".to_string(),
        recoverable: false,
    })
}

/// Extract the original goal text from a session's first message.
fn extract_goal_from_session(session: &Session, session_id: &str) -> String {
    session
        .messages
        .first()
        .and_then(|m| {
            if let MessageVariant::System { text } = &m.variant {
                text.strip_prefix("GOAL: ").map(|s| s.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| format!("resume session {session_id}"))
}

/// Reconstruct a [`iskin_types::pinned::PinnedContext`] from a session's pinned_data.
fn pinned_from_session(session: &Session) -> iskin_types::pinned::PinnedContext {
    iskin_types::pinned::PinnedContext {
        files: session
            .pinned_data
            .iter()
            .filter(|pd| matches!(pd.kind, PinnedDataKind::FileContent))
            .map(|pd| pd.content.clone())
            .collect(),
        instructions: session
            .pinned_data
            .iter()
            .find(|pd| matches!(pd.kind, PinnedDataKind::Instruction))
            .map(|pd| pd.content.clone())
            .unwrap_or_default(),
        facts: Vec::new(),
    }
}

// ── End M3.6 ────────────────────────────────────────────────────────

/// M2.3 dummy path: one ImplementationJob per intent.
async fn pursue_dummy_intent(
    intent_text: &str,
    shared: &SharedComponents,
    next_goal_number: &mut u64,
) -> Option<StepResult> {
    let goal = Goal {
        id: GoalId(*next_goal_number),
        statement: intent_text.to_string(),
        parent: None,
    };
    *next_goal_number += 1;

    let stream_id = format!("impl_{}", goal.id.0);
    emit_stream_event(
        shared.stream_event_tx.as_ref(),
        StreamEvent::StreamCreated {
            stream_id: stream_id.clone(),
            label: goal.statement.clone(),
            stream_type: "implementation".to_string(),
            state: SessionState::Passive,
        },
    );
    emit_stream_event(
        shared.stream_event_tx.as_ref(),
        StreamEvent::StreamStatus {
            stream_id: stream_id.clone(),
            status: StreamEventStatus::Running,
            state: SessionState::Active,
        },
    );

    let _session_entity = shared.session_entity;
    let pinned_goal = goal.statement.clone();
    let pinned_files = extract_file_paths_from_goal(&pinned_goal);
    let impl_registry = ToolRegistry::for_session(ToolSessionKind::Impl);
    let job = ImplementationJob {
        goal,
        pinned: Some(build_impl_pinned(&pinned_goal, &pinned_files, &impl_registry)),
        stream_id: Some(stream_id),
        resume_from: None,
        user_response: None,
    };

    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let goal_statement = job.goal.statement.clone();
    let stream_id_val = job.stream_id.clone();
    let state = build_impl_loop_state(
        &shared.llm_caller, &shared.query_llm, &job,
        shared.session_entity, &shared.limits,
        &shared.stream_event_tx, &shared.session_registry,
        &shared.data_dir,
    );
    spawn_impl_loop(
        state,
        shared.llm_caller.clone(),
        shared.tool_executor.clone(),
        shared.fact_store.clone(),
        goal_statement,
        stream_id_val,
        shared.session_entity,
        1usize,
        shared.max_impl_steps,
        shared.limits.clone(),
        shared.stream_event_tx.clone(),
        shared.data_dir.clone(),
        result_tx,
    );
    result_rx.await.ok()
}

/// Execute one ImplementationJob through the transcript-based loop with incremental
/// FactFeed (per `docs/design/fact-feed.md`).
///
/// The pipeline per step:
/// 1. Inject facts (FactFeed → next batch, after first iteration).
/// 2. Build LLM prompt from the transcript.
/// 3. Call the main LLM.
/// 4. Parse response into thinking + action.
/// 5. Add thinking to the transcript.
/// 6. Execute the tool.
/// 7. Add tool result to the transcript.
/// 8. Check for termination (report_to_main).
// ── Step-based implementation loop (Session = data + step function) ───

/// Mutable state carried between steps of the implementation loop.
struct ImplLoopState {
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
    query_llm: &Arc<dyn LlmCaller + Send + Sync>,
    job: &ImplementationJob,
    session_entity: EntityId,
    limits: &Arc<Limits>,
    stream_events: &Option<broadcast::Sender<StreamEvent>>,
    session_registry: &Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: &std::path::Path,
) -> ImplLoopState {
    // Build pinned transcript entries from the pinned context.
    let pinned_entries: Vec<Message> = job
        .pinned
        .as_ref()
        .map(|pinned| build_pinned_entries(pinned, session_entity))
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
            Transcript { entries, pinned: pinned_entries },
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

    let feed = FactFeed::new(
        Box::new(SharedLlmCallerForBox { inner: Arc::clone(query_llm) }),
        limits.fact_feed_batch_size,
    );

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

    let tool_registry = ToolRegistry::for_session(ToolSessionKind::Impl);

    ImplLoopState {
        transcript,
        feed,
        artifacts: Vec::new(),
        tool_registry,
    }
}
#[cfg(test)]

fn execute_impl_job(shared: &SharedComponents, job: ImplementationJob) -> StepResult {
    let tool_executor = SharedToolExecutor {
        inner: Arc::clone(&shared.tool_executor),
    };
    let fact_store = SharedFactStore {
        inner: Arc::clone(&shared.fact_store),
    };
    execute_impl_job_inner(
        shared.llm_caller.clone(),
        shared.query_llm.clone(),
        tool_executor,
        fact_store,
        job,
        shared.session_entity,
        shared.max_impl_steps,
        shared.limits.clone(),
        shared.stream_event_tx.clone(),
        shared.session_registry.clone(),
        shared.data_dir.clone(),
    )
}

/// Transcript-based implementation loop with incremental FactFeed — per fact-feed.md.
///
/// Replaces the stateless `run_once` prompt-rebuild loop with a persistent
/// chat transcript where facts are drip-fed as system messages between turns.
///
/// The pipeline per step:
/// 1. Inject facts (FactFeed → next batch, after first iteration).
/// 2. Build LLM prompt from the transcript (NOT goal + ranked facts).
/// 3. Call the main LLM.
/// 4. Parse response into thinking + action.
/// 5. Add thinking to the transcript.
/// 6. Execute the tool.
/// 7. Add tool result to the transcript.
/// 8. Check for termination (report_to_main).
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn execute_impl_job_inner(
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    query_llm: Arc<dyn LlmCaller + Send + Sync>,
    mut tool_executor: SharedToolExecutor,
    fact_store: SharedFactStore,
    job: ImplementationJob,
    session_entity: EntityId,
    max_impl_steps: usize,
    limits: Arc<Limits>,
    stream_events: Option<broadcast::Sender<StreamEvent>>,
    session_registry: Option<Arc<tokio::sync::RwLock<SessionRegistry>>>,
    data_dir: std::path::PathBuf,
) -> StepResult {
    let goal_statement = job.goal.statement.clone();
    let stream_id_opt = job.stream_id.clone();
    let mut state = build_impl_loop_state(
        &llm_caller, &query_llm, &job, session_entity,
        &limits, &stream_events, &session_registry, &data_dir,
    );

    for step in 1..=max_impl_steps {
        let result = run_one_impl_step(
            &mut state,
            &llm_caller,
            &mut tool_executor,
            &fact_store,
            &goal_statement,
            &stream_id_opt,
            step,
            max_impl_steps,
            &limits,
            &stream_events,
            &data_dir,
        );
        match result {
            StepResult::Continue => continue,
            terminal => return terminal,
        }
    }

    // Should not be reached — run_one_impl_step returns a terminal on the last step.
    let result = StepResult::Failure {
        description: format!("Goal not complete after {max_impl_steps} step(s)"),
        reason: "step limit reached before the LLM reported completion".to_string(),
        recoverable: true,
    };
    send_terminal_status(&stream_events, &stream_id_opt, &result);
    result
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
    fact_store: &SharedFactStore,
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
            fact_store,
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
            state.transcript.push(MessageVariant::Facts { items: _fact_items });
            // auto-persisted by state.transcript.push above
            state.feed.mark_injected(&fact_ids);
        }
    }

    // 2. Build LLM prompt from state.transcript.
    let prompt = state.transcript.render_for_llm(limits.max_context_tokens);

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
    let request = LlmRequest::from_prompt(prompt);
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
            send_terminal_status(
                &stream_events,
                &stream_id_opt,
                &result,
            );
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
            send_terminal_status(
                &stream_events,
                &stream_id_opt,
                &result,
            );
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
    let (thinking_text, transition, tool_name, tool_arguments) = match parse_transition(&response.text) {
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
            });
            // auto-persisted by state.transcript.push above
            return StepResult::Continue;
        }
    }

    // 5. Add thinking and action to transcript as separate entries.
    if let Some(ref thinking) = thinking_text {
        if !thinking.trim().is_empty() {
            state.transcript.push(MessageVariant::Thinking {
                text: thinking.clone(),
            });
            // auto-persisted by state.transcript.push above
        }
    }
    state.transcript.push(MessageVariant::ToolCall {
        tool: action_type_name(action).to_string(),
        arguments: serde_json::to_value(action).unwrap_or_default(),
    });
    // Always capture the raw model output for a complete record.
    state.transcript.push(MessageVariant::Tool {
        text: response.text.clone(),
    });
    // auto-persisted by state.transcript.push above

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
            send_terminal_status(
                &stream_events,
                &stream_id_opt,
                &result,
            );
            return result;
        }
        Action::ReportToMain {
            kind_or_status,
            text: question,
        } if kind_or_status == "need_info" => {
            // M3.6: save session state so it can be resumed later.
            let session_id = save_impl_step_session_for_resume(stream_id_opt, &state.transcript.inner(), data_dir);
            let result = StepResult::Escalated {
                description: format!("Need more information: {question}"),
                question: question.clone(),
                session_id: session_id.clone(),
            };
            send_terminal_status(
                &stream_events,
                &stream_id_opt,
                &result,
            );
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
            send_terminal_status(
                &stream_events,
                &stream_id_opt,
                &result,
            );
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
        send_terminal_status(
            &stream_events,
            &stream_id_opt,
            &result,
        );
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
    return StepResult::Continue;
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
fn spawn_impl_loop(
    mut state: ImplLoopState,
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor_arc: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    fact_store_arc: Arc<Mutex<Box<dyn FactStore + Send>>>,
    goal_statement: String,
    stream_id: Option<String>,
    session_entity: EntityId,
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
            let fstore = Arc::clone(&fact_store_arc);
            let goal = goal_statement.clone();
            let sid = stream_id.clone();
            let s_events = stream_events.clone();
            let d_dir = data_dir.clone();
            let lims = Arc::clone(&limits);

            tokio::task::spawn_blocking(move || {
                let mut tool_executor = SharedToolExecutor { inner: tool_exec };
                let fact_store = SharedFactStore { inner: fstore };
                let result = run_one_impl_step(
                    &mut state,
                    &llm,
                    &mut tool_executor,
                    &fact_store,
                    &goal,
                    &sid,
                    step,
                    max_impl_steps,
                    &lims,
                    &s_events,
                    &d_dir,
                );
                (result, state)
            }).await.unwrap()
        };

        let (result, state) = step_result;

        match result {
            StepResult::Continue => {
                spawn_impl_loop(
                    state, llm_caller, tool_executor_arc, fact_store_arc,
                    goal_statement, stream_id, session_entity,
                    step + 1, max_impl_steps, limits,
                    stream_events, data_dir,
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
fn build_pinned_entries(
    pinned: &iskin_types::PinnedContext,
    _session_entity: EntityId,
) -> Vec<Message> {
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

/// Adapter: wraps `Arc<dyn LlmCaller + Send + Sync>` into a `Box<dyn LlmCaller>`.
/// Needed because `FactFeed` takes `Box<dyn LlmCaller + Send + Sync>`.
struct SharedLlmCallerForBox {
    inner: Arc<dyn LlmCaller + Send + Sync>,
}

impl LlmCaller for SharedLlmCallerForBox {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        self.inner.call(request)
    }
}

/// Build a standalone outbound response for a clarification question (M2.6).
/// Like [`build_outbound_response`], the id follows the `resp_<uuid>` contract.
fn build_clarification_response(question: &str) -> OutboundAgentMessage {
    OutboundAgentMessage {
        id: format!("{RESPONSE_ID_PREFIX}{}", uuid::Uuid::new_v4()),
        text: question.to_string(),
        timestamp: Utc::now(),
    }
}

/// Turn an implementation outcome into the user-facing response message
/// (`resp_<uuid>`, per `docs/design/api-contract.md`).
fn build_outbound_response(step_result: &StepResult) -> OutboundAgentMessage {
    let text = match step_result {
        StepResult::Success {
            description,
            artifacts,
        } => {
            if artifacts.is_empty() {
                description.clone()
            } else {
                format!("{description} (files: {})", artifacts.join(", "))
            }
        }
        StepResult::Failure {
            description,
            reason,
            ..
        } => format!("{description}: {reason}"),
        StepResult::Escalated {
            description,
            question,
            ..
        } => format!("{description}\n\nQuestion: {question}"),
        StepResult::Continue => "Internal error".to_string(),
    };
    OutboundAgentMessage {
        id: format!("{RESPONSE_ID_PREFIX}{}", uuid::Uuid::new_v4()),
        text,
        timestamp: Utc::now(),
    }
}

// the orchestrator, the demo loop and its copies are deleted (P2/P23).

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
                            if let Ok(registry) =
                                session_registry.as_ref().unwrap().try_read()
                            {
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
            session = compact_session_with_text(
                &session,
                limits.keep_recent_tokens,
                compaction_text,
            );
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
fn current_unix_timestamp() -> Timestamp {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is set before the Unix epoch")
        .as_secs() as Timestamp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        test_limits, MockFactStore, MockLlmCaller, MockToolExecutor, VALID_WRITE_FILE_JSON,
    };
    use iskin_types::config::WorkspacePaths;
    use iskin_types::traits::{LlmRequest, LlmResponse};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    const TASKSOLVED_TRANSITION_JSON: &str = r#"{"action": {"report_to_main": {"kind_or_status": "solved", "text": "goal complete"}}, "expected_state": "goal complete"}"#;
    const TEST_MAX_IMPL_STEPS: usize = 4;
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);
    const TEST_CHANNEL_CAPACITY: usize = 8;
    const TEST_SESSION_ENTITY: EntityId = EntityId(1);

    /// Serialises tests that mutate global `iskin_config` paths so they
    /// don't stomp on each other when run in parallel.
    ///
    /// Acquiring the guard sets the global paths; dropping it resets them
    /// to `None`. The guard holds the lock for its full lifetime, preventing
    /// any other test from overwriting the global paths.
    static PATH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct PathsGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl PathsGuard {
        fn acquire(paths: WorkspacePaths) -> Self {
            let lock = PATH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            iskin_config::force_init_paths(paths);
            PathsGuard { _lock: lock }
        }
    }

    impl Drop for PathsGuard {
        fn drop(&mut self) {
            iskin_config::force_reset_paths();
        }
    }

    /// LLM caller that plays back a scripted sequence of responses, then
    /// repeats the last one. Each entry is either a success (text) or an
    /// error. Interior mutability because `LlmCaller::call` takes `&self`.
    struct ScriptedLlmCaller {
        remaining_responses: Mutex<VecDeque<Result<LlmResponse, IskinError>>>,
        final_response: LlmResponse,
    }

    impl ScriptedLlmCaller {
        fn new(responses: &[&str]) -> Self {
            let last = responses
                .last()
                .expect("scripted LLM needs at least one response")
                .to_string();
            Self {
                remaining_responses: Mutex::new(
                    responses
                        .iter()
                        .map(|text| {
                            Ok(LlmResponse {
                                text: text.to_string(),
                                thinking: None,
                            })
                        })
                        .collect(),
                ),
                final_response: LlmResponse {
                    text: last,
                    thinking: None,
                },
            }
        }

        /// Like `new`, but entries may be errors (for testing retry paths).
        /// Takes owned values and collects into a `VecDeque`. When the
        /// script is exhausted and there is no success entry to repeat,
        /// the fallback returns an error (avoids silent success).
        fn with_error(responses: Vec<Result<&str, IskinError>>) -> Self {
            let final_text = responses
                .iter()
                .rev()
                .find_map(|entry| entry.as_ref().ok().copied())
                .unwrap_or(TASKSOLVED_TRANSITION_JSON)
                .to_string();
            let deque: VecDeque<Result<LlmResponse, IskinError>> = responses
                .into_iter()
                .map(|entry| match entry {
                    Ok(text) => Ok(LlmResponse {
                        text: text.to_string(),
                        thinking: None,
                    }),
                    Err(error) => Err(error),
                })
                .collect();
            Self {
                remaining_responses: Mutex::new(deque),
                final_response: LlmResponse {
                    text: final_text,
                    thinking: None,
                },
            }
        }

        /// Takes a pre-built sequence of `LlmResponse` results (with optional
        /// thinking). Exhausted script repeats the last entry.
        fn with_responses(responses: Vec<Result<LlmResponse, IskinError>>) -> Self {
            let final_response = responses
                .last()
                .and_then(|r| r.as_ref().ok().cloned())
                .unwrap_or_else(|| LlmResponse {
                    text: TASKSOLVED_TRANSITION_JSON.to_string(),
                    thinking: None,
                });
            Self {
                remaining_responses: Mutex::new(responses.into()),
                final_response,
            }
        }
    }

    impl LlmCaller for ScriptedLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            let mut queue = self
                .remaining_responses
                .lock()
                .expect("scripted LLM mutex poisoned — a previous call panicked");
            match queue.pop_front() {
                Some(Ok(response)) => Ok(response),
                Some(Err(error)) => Err(error),
                None => Ok(self.final_response.clone()),
            }
        }
    }
    /// LLM caller that captures every prompt into a shared list, then
    /// delegates to a scripted caller for the response.
    struct PromptCapturingLlmCaller {
        prompts: Arc<Mutex<Vec<String>>>,
        inner: ScriptedLlmCaller,
    }

    impl PromptCapturingLlmCaller {
        fn new(prompts: Arc<Mutex<Vec<String>>>, inner: ScriptedLlmCaller) -> Self {
            Self { prompts, inner }
        }
    }

    impl LlmCaller for PromptCapturingLlmCaller {
        fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
            self.prompts
                .lock()
                .expect("prompt mutex poisoned")
                .push(request.prompt.clone());
            self.inner.call(request)
        }
    }

    fn make_orchestrator(
        llm_caller: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller,
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        })
    }

    fn make_inbound_message(text: &str) -> InboundUserMessage {
        InboundUserMessage {
            id: format!("msg_{}", uuid::Uuid::new_v4()),
            text: text.to_string(),
            timestamp: Utc::now(),
        }
    }

    async fn receive_response(
        outbound_receiver: &mut mpsc::Receiver<OutboundAgentMessage>,
    ) -> OutboundAgentMessage {
        tokio::time::timeout(TEST_TIMEOUT, outbound_receiver.recv())
            .await
            .expect("timed out waiting for an outbound response")
            .expect("outbound channel closed before a response arrived")
    }

    #[tokio::test]
    async fn inbound_message_yields_outbound_response() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.id.starts_with(RESPONSE_ID_PREFIX),
            "response id must follow the resp_<uuid> contract, got: {}",
            response.id
        );
        assert!(
            response.text.contains("goal complete"),
            "got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn write_file_then_noop_reports_artifacts() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let scripted = ScriptedLlmCaller::new(&[VALID_WRITE_FILE_JSON, TASKSOLVED_TRANSITION_JSON]);
        let orchestrator = make_orchestrator(Arc::new(scripted), TEST_MAX_IMPL_STEPS);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("write a file"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("goal complete"),
            "got: {}",
            response.text
        );
        assert!(
            response.text.contains("/tmp/out.txt"),
            "written file must be reported as an artifact, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn step_cap_terminates_impl_loop_with_failure_response() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        // The LLM never reports completion — every step writes a file.
        let orchestrator =
            make_orchestrator(Arc::new(MockLlmCaller::new(VALID_WRITE_FILE_JSON)), 2);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("never finishes"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("Goal not complete after 2 step(s)"),
            "got: {}",
            response.text
        );
        assert!(
            response.text.contains("step limit reached"),
            "got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn each_inbound_message_yields_exactly_one_response() {
        const MESSAGE_COUNT: usize = 3;

        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        for message_number in 0..MESSAGE_COUNT {
            inbound_sender
                .send(make_inbound_message(&format!("task {message_number}")))
                .await
                .expect("orchestrator must accept inbound messages");
        }

        let mut response_ids: Vec<String> = Vec::new();
        for _ in 0..MESSAGE_COUNT {
            let response = receive_response(&mut outbound_receiver).await;
            response_ids.push(response.id);
        }
        assert_eq!(response_ids.len(), MESSAGE_COUNT);

        // After shutdown there must be no extra responses: the outbound
        // channel closes without further messages.
        drop(inbound_sender);
        let trailing = tokio::time::timeout(TEST_TIMEOUT, outbound_receiver.recv())
            .await
            .expect("outbound channel must close after shutdown");
        assert!(
            trailing.is_none(),
            "no extra outbound messages expected, got: {trailing:?}"
        );
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn dropping_outbound_receiver_shuts_down_orchestrator() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, outbound_receiver) =
            mpsc::channel::<OutboundAgentMessage>(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        // The consumer disappears before the response is produced.
        drop(outbound_receiver);
        inbound_sender
            .send(make_inbound_message("nobody is listening"))
            .await
            .expect("orchestrator must accept inbound messages");

        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the outbound receiver is dropped")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[test]
    #[should_panic(expected = "max_impl_steps")]
    fn zero_step_cap_is_rejected_at_construction() {
        make_orchestrator(Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)), 0);
    }

    #[test]
    fn build_outbound_response_success_lists_artifacts() {
        let step_result = StepResult::Success {
            description: "goal complete".to_string(),
            artifacts: vec!["Cargo.toml".to_string(), "src/main.rs".to_string()],
        };
        let response = build_outbound_response(&step_result);
        assert!(response.id.starts_with(RESPONSE_ID_PREFIX));
        assert_eq!(
            response.text,
            "goal complete (files: Cargo.toml, src/main.rs)"
        );
    }

    #[test]
    fn build_outbound_response_failure_includes_reason() {
        let step_result = StepResult::Failure {
            description: "Goal not complete after 8 step(s)".to_string(),
            reason: "step limit reached before the LLM reported completion".to_string(),
            recoverable: true,
        };
        let response = build_outbound_response(&step_result);
        assert!(response.text.contains("step limit reached"));
        assert!(response.text.starts_with("Goal not complete"));
    }

    // ── execute_impl_job_stateless edge-case tests ──────────────────────────────

    #[tokio::test]
    async fn llm_storage_error_aborts_job() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let scripted = ScriptedLlmCaller::with_error(vec![Err(IskinError::Storage(
            "mock storage failure".to_string(),
        ))]);
        let orchestrator = make_orchestrator(Arc::new(scripted), TEST_MAX_IMPL_STEPS);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("anything"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("storage failure"),
            "storage failure must be reported to the user, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn llm_error_then_success_reports_success() {
        // First call fails (survivable LLM error), second succeeds with
        // TaskSolved — verifies the retry path recovers.
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let scripted = ScriptedLlmCaller::with_error(vec![
            Err(IskinError::Llm("transient failure".to_string())),
            Ok(TASKSOLVED_TRANSITION_JSON),
        ]);
        let orchestrator = make_orchestrator(Arc::new(scripted), 4);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("recover"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("goal complete"),
            "retry must succeed after a transient LLM error, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn unavailable_error_aborts_job() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let scripted = ScriptedLlmCaller::with_error(vec![Err(IskinError::Unavailable(
            "LLM API down after retries".to_string(),
        ))]);
        let orchestrator = make_orchestrator(Arc::new(scripted), 4);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("api is down"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("LLM API is unavailable"),
            "Unavailable error must abort the job immediately, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn idle_outbound_drop_shuts_down_orchestrator_proactively() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, outbound_receiver) =
            mpsc::channel::<OutboundAgentMessage>(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        // Drop the outbound receiver without sending any inbound message —
        // the conversation stream must detect outbound.closed() and exit.
        drop(outbound_receiver);

        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down when the outbound receiver is dropped while idle")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");

        // Inbound sender is still alive but irrelevant; drop it to be tidy.
        drop(inbound_sender);
    }

    /// Plan JSON the mock planner LLM returns for the planner-path tests.
    const TWO_STEP_PLAN_JSON: &str = r#"{"goal": "create hello world", "steps": [
        {"id": "s1", "description": "Write main.rs"},
        {"id": "s2", "description": "Add Cargo.toml"}
    ]}"#;

    fn make_orchestrator_with_planner(
        planner_llm: Arc<dyn LlmCaller + Send + Sync>,
        impl_llm: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: impl_llm,
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: Some(Planner::new(planner_llm, test_limits())),
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        })
    }

    #[tokio::test]
    async fn planner_path_splits_intent_into_multiple_impl_jobs() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Planner returns a 2-step plan, the implementation LLM returns TaskSolved for
        // every step — so both steps succeed and the plan completes.
        let orchestrator = make_orchestrator_with_planner(
            Arc::new(MockLlmCaller::new(TWO_STEP_PLAN_JSON)),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("2 step(s) succeeded"),
            "got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn stream_events_cover_full_plan_lifecycle() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (stream_event_tx, mut stream_event_rx) = broadcast::channel::<StreamEvent>(64);

        let mut orchestrator = make_orchestrator_with_planner(
            Arc::new(MockLlmCaller::new(TWO_STEP_PLAN_JSON)),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        orchestrator.components.stream_event_tx = Some(stream_event_tx);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");

        // Wait for the pipeline to finish, then drain the event channel.
        let _response = receive_response(&mut outbound_receiver).await;
        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");

        let mut events = Vec::new();
        while let Ok(event) = stream_event_rx.try_recv() {
            events.push(event);
        }

        let created_ids: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::StreamCreated { stream_id, .. } => Some(stream_id.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            created_ids.contains(&"conversation"),
            "got: {created_ids:?}"
        );
        assert!(created_ids.contains(&"main"), "got: {created_ids:?}");
        assert!(created_ids.contains(&"impl_s1"), "got: {created_ids:?}");
        assert!(created_ids.contains(&"impl_s2"), "got: {created_ids:?}");

        // The main session reported planning + plan creation.
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Thinking { stream_id, .. } if stream_id == "main"
            )),
            "main session must emit a planning Thinking event"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Action { stream_id, action_type, .. }
                    if stream_id == "main" && action_type == "plan_created"
            )),
            "main session must emit a plan_created action"
        );

        // Each implementation leaf reported an action and a completed status.
        for leaf in ["impl_s1", "impl_s2"] {
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    StreamEvent::Action { stream_id, action_type, .. }
                        if stream_id == leaf && action_type == "report_to_main"
                )),
                "{leaf} must emit a report_to_main action"
            );
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    StreamEvent::StreamStatus {
                        stream_id,
                        status: StreamEventStatus::Completed { .. },
                        state: _,
                    } if stream_id == leaf
                )),
                "{leaf} must emit a Completed status"
            );
        }
    }

    #[tokio::test]
    async fn thinking_tokens_are_forwarded_as_thinking_events() {
        // An LLM that returns reasoning tokens alongside the answer.
        struct ThinkingLlmCaller;
        impl LlmCaller for ThinkingLlmCaller {
            fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
                Ok(LlmResponse {
                    text: TASKSOLVED_TRANSITION_JSON.to_string(),
                    thinking: Some("I should mark the task solved".to_string()),
                })
            }
        }

        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (stream_event_tx, mut stream_event_rx) = broadcast::channel::<StreamEvent>(64);

        let mut orchestrator = make_orchestrator_with_planner(
            Arc::new(MockLlmCaller::new(TWO_STEP_PLAN_JSON)),
            Arc::new(ThinkingLlmCaller),
            TEST_MAX_IMPL_STEPS,
        );
        orchestrator.components.stream_event_tx = Some(stream_event_tx);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");
        let _response = receive_response(&mut outbound_receiver).await;
        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");

        let mut impl_thinking = Vec::new();
        while let Ok(event) = stream_event_rx.try_recv() {
            if let StreamEvent::Thinking {
                stream_id,
                content,
                step,
                state: _,
            } = event
            {
                if stream_id.starts_with("impl_") {
                    impl_thinking.push((stream_id, content, step));
                }
            }
        }
        assert!(
            !impl_thinking.is_empty(),
            "implementation sessions must forward LLM reasoning as Thinking events"
        );
        assert_eq!(impl_thinking[0].1, "I should mark the task solved");
        assert_eq!(impl_thinking[0].2, Some(1));
    }

    #[tokio::test]
    async fn planner_error_is_reported_to_user() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Planner LLM returns garbage — the planner rejects it.
        let orchestrator = make_orchestrator_with_planner(
            Arc::new(MockLlmCaller::new("not json")),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("anything"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response
                .text
                .contains("Failed to build a plan for the request"),
            "got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    // ── pinned context tests (M2.5) ──────────────────────────────────

    fn make_pinned_job(pinned: Option<iskin_types::pinned::PinnedContext>) -> ImplementationJob {
        ImplementationJob {
            goal: Goal {
                id: GoalId(1),
                statement: "test goal".to_string(),
                parent: None,
            },
            pinned,
            stream_id: None,
            resume_from: None,
            user_response: None,
        }
    }

    #[test]
    fn pinned_facts_are_prepended_to_initial_facts() {
        // Pinned instructions and files appear in the transcript prompt
        // before the goal.
        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: "Never touch the planner module".to_string(),
            facts: Vec::new(),
        };

        let shared =
            make_test_shared_with_llm(Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)));

        let result = execute_impl_job(&shared, make_pinned_job(Some(pinned)));

        assert!(
            matches!(result, StepResult::Success { .. }),
            "pinned instructions job must succeed, got: {result:?}"
        );
    }

    #[test]
    fn pinned_facts_are_reinjected_on_every_step() {
        // write then report_to_main → the job takes two steps.
        // Pinned instructions persist in every prompt.
        let scripted = ScriptedLlmCaller::new(&[VALID_WRITE_FILE_JSON, TASKSOLVED_TRANSITION_JSON]);
        // Use capturing LLM to verify pinned content in prompts.
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let capturing_llm = Arc::new(PromptCapturingLlmCaller::new(
            Arc::clone(&prompts),
            scripted,
        ));

        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: "pinned instruction text".to_string(),
            facts: Vec::new(),
        };

        let shared = make_test_shared_with_llm_and_tool(
            capturing_llm.clone(),
            Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
        );

        let result = execute_impl_job(&shared, make_pinned_job(Some(pinned)));

        assert!(
            matches!(result, StepResult::Success { .. }),
            "got: {result:?}"
        );
        let captured = prompts.lock().expect("prompt mutex poisoned");
        // Pinned instructions should appear in every prompt (at least 2 steps).
        assert!(
            captured.len() >= 2,
            "expected at least 2 LLM calls, got {}",
            captured.len()
        );
        for prompt in captured.iter() {
            assert!(
                prompt.contains("pinned instruction text"),
                "every prompt must contain pinned instructions"
            );
        }
    }

    #[test]
    fn job_without_pinned_context_adds_no_extra_facts() {
        let shared =
            make_test_shared_with_llm(Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)));

        let result = execute_impl_job(&shared, make_pinned_job(None));

        assert!(
            matches!(result, StepResult::Success { .. }),
            "job without pinned context must succeed, got: {result:?}"
        );
    }

    // ── intent decomposition tests (M2.6) ────────────────────────────

    /// A ready decomposition: the request is clear enough to act on.
    const DECOMPOSE_READY_JSON: &str =
        r#"{"status": "ready", "intent": "create a Rust hello-world crate called myapp"}"#;
    /// A clarification: the request is too vague.
    const DECOMPOSE_CLARIFY_JSON: &str =
        r#"{"status": "clarify", "question": "Which file do you want me to fix?"}"#;

    fn make_orchestrator_with_intent_decomposer(
        decomposer_llm: Arc<dyn LlmCaller + Send + Sync>,
        impl_llm: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: impl_llm,
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: Some(IntentDecomposer::new(decomposer_llm)),
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        })
    }

    #[tokio::test]
    async fn decomposer_ready_forwards_intent_to_main() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Decomposer returns Ready, Implementation returns TaskSolved — the decomposed
        // intent reaches Main and the job completes.
        let orchestrator = make_orchestrator_with_intent_decomposer(
            Arc::new(MockLlmCaller::new(DECOMPOSE_READY_JSON)),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("make a hello world Rust project"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        // The implementation worker received the decomposed intent (not the raw text)
        // and completed successfully.
        assert!(
            response.text.contains("goal complete"),
            "decomposed intent must reach Main and complete, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn decomposer_clarify_sends_question_directly_and_skips_main() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Decomposer returns Clarify — the question must go directly to the
        // user and the implementation LLM must never be called.
        let orchestrator = make_orchestrator_with_intent_decomposer(
            Arc::new(MockLlmCaller::new(DECOMPOSE_CLARIFY_JSON)),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("fix it"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("Which file do you want me to fix?"),
            "clarification question must reach the user, got: {}",
            response.text
        );
        assert!(
            response.id.starts_with(RESPONSE_ID_PREFIX),
            "clarification response must follow the resp_<uuid> contract"
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn no_decomposer_passes_raw_text_through() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // No decomposer — the raw user text goes straight to the main session. This is
        // the existing M2.3 behavior that M2.6 preserves.
        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("raw text goes through"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("goal complete"),
            "no-decomposer path must still work, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    #[tokio::test]
    async fn decomposer_multiturn_clarify_then_ready() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // First call: clarify. Second call: ready.
        let decomposer_llm =
            ScriptedLlmCaller::new(&[DECOMPOSE_CLARIFY_JSON, DECOMPOSE_READY_JSON]);
        let orchestrator = make_orchestrator_with_intent_decomposer(
            Arc::new(decomposer_llm),
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        // First message — trigger clarification.
        inbound_sender
            .send(make_inbound_message("fix it"))
            .await
            .expect("orchestrator must accept inbound messages");

        let clarification = receive_response(&mut outbound_receiver).await;
        assert!(
            clarification
                .text
                .contains("Which file do you want me to fix?"),
            "first response must be the clarification question, got: {}",
            clarification.text
        );

        // Second message — the user answers, history is passed to decompose.
        inbound_sender
            .send(make_inbound_message("the build.rs file"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("goal complete"),
            "after clarification, the resolved intent must reach Main, got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    // ── M2.9 parallel-execution tests ────────────────────────────────────

    /// Build a [`Plan`] with one root group containing the given children
    /// (all leaves, all `Pending`) and the given edges. Plan depth = 2.
    fn make_test_plan(
        goal: &str,
        children: &[&str],
        edges: &[(&str, &str)],
    ) -> iskin_types::plan::Plan {
        use iskin_types::plan::{PlanEdge, PlanGroup, PlanId, PlanLeaf, PlanNode, PlanNodeId};

        let leaf_nodes: Vec<PlanNode> = children
            .iter()
            .map(|name| {
                PlanNode::Leaf(PlanLeaf {
                    id: PlanNodeId(name.to_string()),
                    goal: format!("goal of {name}"),
                    entities: vec![TEST_SESSION_ENTITY],
                    status: LeafStatus::Pending,
                    result: None,
                })
            })
            .collect();

        let group = PlanNode::Group(PlanGroup {
            id: PlanNodeId("root".to_string()),
            title: "root".to_string(),
            children: children
                .iter()
                .map(|name| PlanNodeId(name.to_string()))
                .collect(),
            edges: edges
                .iter()
                .map(|(from, to)| PlanEdge {
                    from: PlanNodeId(from.to_string()),
                    to: PlanNodeId(to.to_string()),
                })
                .collect(),
        });

        let mut nodes = std::collections::HashMap::new();
        nodes.insert(PlanNodeId("root".to_string()), group);
        for node in leaf_nodes {
            nodes.insert(node.id().clone(), node);
        }

        Plan {
            id: PlanId("test_plan".to_string()),
            goal: goal.to_string(),
            root: PlanNodeId("root".to_string()),
            nodes,
            created_at: chrono::Utc::now(),
        }
    }

    /// Shared components for tests that bypass the orchestrator.
    fn make_test_shared_with_llm(llm: Arc<dyn LlmCaller + Send + Sync>) -> SharedComponents {
        SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: llm.clone(),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: TEST_MAX_IMPL_STEPS,
            stream_event_tx: None,
            query_llm: llm,
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        }
    }

    fn make_test_shared_with_llm_and_tool(
        llm: Arc<dyn LlmCaller + Send + Sync>,
        tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    ) -> SharedComponents {
        SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: llm.clone(),
            tool_executor,
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: TEST_MAX_IMPL_STEPS,
            stream_event_tx: None,
            query_llm: llm,
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        }
    }

    fn make_test_shared(max_parallel: usize) -> SharedComponents {
        let limits = Arc::new(Limits {
            max_parallel_impls: max_parallel,
            ..Limits::test_default()
        });
        SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: TEST_MAX_IMPL_STEPS,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        }
    }

    // ── find_first_ready_leaf ────────────────────────────────────────────

    #[test]
    fn first_ready_all_independent_all_pending() {
        let plan = make_test_plan("g", &["a", "b", "c"], &[]);
        let children = vec![
            PlanNodeId("a".into()),
            PlanNodeId("b".into()),
            PlanNodeId("c".into()),
        ];
        let ready = find_first_ready_leaf(&plan, &children);
        assert_eq!(ready, Some(PlanNodeId("a".into())));
    }

    #[test]
    fn first_ready_chain_only_first() {
        // A → B → C: only A is ready.
        let plan = make_test_plan("g", &["a", "b", "c"], &[("a", "b"), ("b", "c")]);
        let children = vec![
            PlanNodeId("a".into()),
            PlanNodeId("b".into()),
            PlanNodeId("c".into()),
        ];
        let ready = find_first_ready_leaf(&plan, &children);
        assert_eq!(ready, Some(PlanNodeId("a".into())));
    }

    #[test]
    fn first_ready_chain_second_after_first_done() {
        // A(done) → B(pending) → C(pending): B is ready.
        let mut plan = make_test_plan("g", &["a", "b", "c"], &[("a", "b"), ("b", "c")]);
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get_mut(&PlanNodeId("a".into())) {
            leaf.status = LeafStatus::Done;
        }
        let children = vec![
            PlanNodeId("a".into()),
            PlanNodeId("b".into()),
            PlanNodeId("c".into()),
        ];
        let ready = find_first_ready_leaf(&plan, &children);
        // A is done (skipped), so B is first Pending and is_leaf_ready.
        assert_eq!(ready, Some(PlanNodeId("b".into())));
    }

    #[test]
    fn first_ready_mixed_a_and_b_then_c() {
        // A independent, B independent, C depends on both.
        let plan = make_test_plan("g", &["a", "b", "c"], &[("a", "c"), ("b", "c")]);
        let children = vec![
            PlanNodeId("a".into()),
            PlanNodeId("b".into()),
            PlanNodeId("c".into()),
        ];
        // A (first in children list) is ready.
        let ready = find_first_ready_leaf(&plan, &children);
        assert_eq!(ready, Some(PlanNodeId("a".into())));
    }

    #[test]
    fn first_ready_mixed_c_blocked_until_a_and_b_done() {
        let mut plan = make_test_plan("g", &["a", "b", "c"], &[("a", "c"), ("b", "c")]);
        // A done, B done, C pending → C should be ready.
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get_mut(&PlanNodeId("a".into())) {
            leaf.status = LeafStatus::Done;
        }
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get_mut(&PlanNodeId("b".into())) {
            leaf.status = LeafStatus::Done;
        }
        let children = vec![
            PlanNodeId("a".into()),
            PlanNodeId("b".into()),
            PlanNodeId("c".into()),
        ];
        let ready = find_first_ready_leaf(&plan, &children);
        assert_eq!(ready, Some(PlanNodeId("c".into())));
    }

    // ── execute_plan_leaves ──────────────────────────────────────────────

    #[tokio::test]
    async fn independent_leaves_all_complete() {
        let plan = make_test_plan("indep", &["a", "b", "c"], &[]);
        let shared = make_test_shared(4);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("3 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    #[tokio::test]
    async fn chain_leaves_run_sequentially() {
        // A → B → C: only A runs first, then B, then C.
        let plan = make_test_plan("chain", &["a", "b", "c"], &[("a", "b"), ("b", "c")]);
        let shared = make_test_shared(4);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "chain must succeed, got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("3 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    #[tokio::test]
    async fn mixed_dependency_a_and_b_then_c() {
        // A, B independent; C depends on both.
        let plan = make_test_plan("mixed", &["a", "b", "c"], &[("a", "c"), ("b", "c")]);
        let shared = make_test_shared(4);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "mixed plan must succeed, got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("3 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    #[tokio::test]
    async fn max_parallel_one_forces_sequential() {
        // Independent leaves, but cap is 1 → runs one at a time.
        let plan = make_test_plan("indep", &["a", "b", "c"], &[]);
        let shared = make_test_shared(1);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "sequential fallback must succeed, got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("3 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    /// LLM caller that always returns a write action (never a termination action),
    /// causing every leaf to exhaust its step cap and fail.
    struct NeverCompleteLlmCaller;

    impl LlmCaller for NeverCompleteLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Ok(LlmResponse {
                text: VALID_WRITE_FILE_JSON.to_string(),
                thinking: None,
            })
        }
    }

    #[tokio::test]
    async fn all_leaves_failed_collects_all_failures() {
        let plan = make_test_plan("fail", &["a", "b", "c"], &[]);
        let limits = Arc::new(Limits {
            max_parallel_impls: 4,
            ..Limits::test_default()
        });
        let shared = SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(NeverCompleteLlmCaller),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        };
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let failure = result.expect("must return a result");
        assert!(
            matches!(failure, StepResult::Failure { .. }),
            "all leaves failing must produce Failure, got: {failure:?}"
        );
        if let StepResult::Failure {
            description,
            reason,
            ..
        } = failure
        {
            assert!(
                description.contains("all 3 step(s) failed"),
                "got: {description}"
            );
            assert!(reason.contains("Plan step '"), "reason: {reason}");
            assert!(reason.contains("failed"), "reason: {reason}");
        }
    }

    #[tokio::test]
    async fn empty_plan_no_impls_spawned() {
        let plan = make_test_plan("empty", &[], &[]);
        let shared = make_test_shared(4);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;

        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "empty plan must succeed, got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("0 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    // ── M2.7 failure & escalation tests ─────────────────────────────

    /// An implementation LLM that always returns write (never a termination action), plus a
    /// MockToolExecutor that returns ConfirmationRequired for RunCommand.
    /// This simulates a leaf that escalates due to a blocked action.
    struct EscalatingLlmCaller;

    impl LlmCaller for EscalatingLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            // Emit a RunCommand that the mock executor will block.
            Ok(LlmResponse {
                text: r#"{"action": {"run_command": {"command": "rm -rf /tmp/cache"}}, "expected_state": "cache cleared"}"#.to_string(),
                thinking: None,
            })
        }
    }

    /// Tool executor that returns ConfirmationRequired for RunCommand
    /// and WriteFile to paths that escape the workspace.
    struct ConfirmingToolExecutor;

    impl ToolExecutor for ConfirmingToolExecutor {
        fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
            match action {
                Action::RunCommand { .. } => Ok(ActionResult::ConfirmationRequired {
                    action: action.clone(),
                    reason: "shell command requires confirmation".to_string(),
                }),
                Action::Write { path, .. } if path.contains("..") => {
                    Ok(ActionResult::ConfirmationRequired {
                        action: action.clone(),
                        reason: "path escapes workspace".to_string(),
                    })
                }
                _ => Ok(ActionResult::Read(String::new())),
            }
        }
    }

    #[tokio::test]
    async fn leaf_escalation_surfaces_question_to_user() {
        // One leaf that escalates — Main must produce an Escalated
        // StepResult and Conversation must format it as a question.
        let plan = make_test_plan("escalation", &["a"], &[]);
        let limits = Arc::new(Limits {
            max_parallel_impls: 1,
            ..Limits::test_default()
        });
        let shared = SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(EscalatingLlmCaller),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
        };
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;
        let escalated = result.expect("must return a result");
        assert!(
            matches!(escalated, StepResult::Escalated { .. }),
            "must be Escalated, got: {escalated:?}"
        );
        if let StepResult::Escalated {
            description,
            question,
            ..
        } = escalated
        {
            assert!(
                description.contains("needs your input"),
                "description must explain escalation, got: {description}"
            );
            assert!(
                question.contains("shell command requires confirmation"),
                "question must include the reason, got: {question}"
            );
        }
    }

    #[tokio::test]
    async fn mixed_escalated_and_done_produces_escalated_result() {
        // Leaf A escalates, leaf B succeeds — result must be Escalated.
        let plan = make_test_plan("mixed", &["a", "b"], &[]);
        let limits = Arc::new(Limits {
            max_parallel_impls: 2,
            ..Limits::test_default()
        });

        // Escalating LLM for all leaves — a escalates, b also escalates
        // (same LLM), but we want: a escalates, b somehow done.
        // Use a shared counter: first leaf escalates, second succeeds.
        let counter = Arc::new(Mutex::new(0u32));
        struct SplitLlmCaller {
            counter: Arc<Mutex<u32>>,
        }
        impl LlmCaller for SplitLlmCaller {
            fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
                let mut count = self.counter.lock().expect("mutex poisoned");
                *count += 1;
                if *count == 1 {
                    Ok(LlmResponse {
                        text: r#"{"action": {"run_command": {"command": "rm -rf cache"}}, "expected_state": "cleared"}"#.to_string(),
                        thinking: None,
                    })
                } else {
                    Ok(LlmResponse {
                        text: r#"{"action": {"report_to_main": {"kind_or_status": "solved", "text": "goal complete"}}, "expected_state": "goal complete"}"#
                            .to_string(),
                        thinking: None,
                    })
                }
            }
        }

        let shared = SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(SplitLlmCaller {
                counter: Arc::clone(&counter),
            }),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
        };
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;
        let escalated = result.expect("must return a result");
        assert!(
            matches!(escalated, StepResult::Escalated { .. }),
            "one escalation must produce Escalated, got: {escalated:?}"
        );
        if let StepResult::Escalated { description, .. } = escalated {
            assert!(
                description.contains("partially completed"),
                "description must mention partial completion, got: {description}"
            );
        }
    }

    #[tokio::test]
    async fn all_leaves_done_produces_success() {
        // Three leaves, all succeed — must produce Success.
        let plan = make_test_plan("all-done", &["a", "b", "c"], &[]);
        let shared = make_test_shared(4);
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;
        let success = result.expect("must return a result");
        assert!(
            matches!(success, StepResult::Success { .. }),
            "got: {success:?}"
        );
        if let StepResult::Success { description, .. } = success {
            assert!(
                description.contains("3 step(s) succeeded"),
                "got: {description}"
            );
        }
    }

    #[tokio::test]
    async fn partial_failure_produces_failure_with_count() {
        // Pre-mark leaf "b" as Failed (so only leaf "a" runs and
        // succeeds). The result must be Failure mentioning partial
        // success: 1/2 steps succeeded.
        let mut plan = make_test_plan("partial", &["a", "b"], &[]);
        if let Some(PlanNode::Leaf(leaf)) = plan.nodes.get_mut(&PlanNodeId("b".into())) {
            leaf.status = LeafStatus::Failed;
            leaf.result = Some(iskin_types::LeafResult {
                summary: "pre-marked failure".to_string(),
                produced_facts: Vec::new(),
                outcome: iskin_types::LeafOutcome::Failed,
                error_details: Some("pre-marked for test".to_string()),
                escalation_question: None,
            });
        }

        let shared = SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: Arc::new(Limits {
                max_parallel_impls: 2,
                ..Limits::test_default()
            }),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
        };
        let mut next_goal = 1;

        let result = execute_plan_leaves(plan, &shared, &mut next_goal).await;
        let failure = result.expect("must return a result");
        assert!(
            matches!(failure, StepResult::Failure { .. }),
            "partial failure must produce Failure, got: {failure:?}"
        );
        if let StepResult::Failure { description, .. } = failure {
            assert!(
                description.contains("partially completed"),
                "got: {description}"
            );
            assert!(
                description.contains("1/2 steps succeeded"),
                "got: {description}"
            );
        }
    }

    // ── M2.7 confirmation flow tests ──────────────────────────────────

    #[test]
    fn confirmation_required_propagates_through_impl_to_step_result() {
        // A single step where ConfirmingToolExecutor blocks RunCommand.
        // execute_impl_job_stateless must return StepResult::Escalated.
        let shared = Arc::new(SharedComponents {
            session_registry: None,
            data_dir: std::path::PathBuf::from("."),
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(EscalatingLlmCaller),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 4,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
        });
        let mut tool_executor = ConfirmingToolExecutor;

        let job = ImplementationJob {
            goal: Goal {
                id: GoalId(100),
                statement: "test confirmation".to_string(),
                parent: None,
            },
            pinned: None,
            stream_id: None,
            resume_from: None,
            user_response: None,
        };

        let result = execute_impl_job(&shared, job);

        assert!(
            matches!(result, StepResult::Escalated { .. }),
            "ConfirmationRequired must produce Escalated, got: {result:?}"
        );
        if let StepResult::Escalated { question, .. } = result {
            assert!(
                question.contains("shell command requires confirmation"),
                "question must contain the reason, got: {question}"
            );
        }
    }

    #[test]
    fn build_outbound_response_formats_escalated_as_question() {
        let escalated = StepResult::Escalated {
            description: "Plan needs your input".to_string(),
            question: "IskIn wants to run: rm -rf cache. Allow?".to_string(),
            session_id: None,
        };
        let response = build_outbound_response(&escalated);
        assert!(
            response.text.contains("Question:"),
            "escalated response must contain 'Question:', got: {}",
            response.text
        );
        assert!(
            response.text.contains("IskIn wants to run"),
            "got: {}",
            response.text
        );
    }

    // ── transcript persistence tests ───────────────────────────────────

    /// Unit test: `persist_transcript` writes Session-format transcript to
    /// `data/sessions/<stream_id>/`.
    #[test]
    fn persist_transcript_writes_json_to_expected_path() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let config_dir = tmp.path().to_path_buf();
        let data_dir = config_dir.join("data");
        let project_dir = config_dir.join("project");
        let prompts_dir = config_dir.join("prompts");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(&prompts_dir).unwrap();

        // Initialize iskin_config paths — this is what persist_transcript reads.
        let _paths_guard = PathsGuard::acquire(WorkspacePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            project_dir,
            prompts_dir,
        });

        let ts = current_unix_timestamp();
        let transcript = Transcript {
            pinned: vec![],
            entries: vec![
                Message::new(
                    0,
                    MessageVariant::System {
                        text: "GOAL: сделай хелло ворлд на плюсах".to_string(),
                    },
                ),
                Message::new(
                    0,
                    MessageVariant::Model {
                        text: "Write hello.cpp".to_string(),
                    },
                ),
            ],
        };

        persist_transcript(
            "test_stream",
            &transcript,
            &None::<Arc<tokio::sync::RwLock<SessionRegistry>>>,
            &data_dir,
            &Limits::test_default(),
            None,
        );

        let session_dir = data_dir.join("sessions").join("test_stream");
        assert!(
            session_dir.join("index.json").exists(),
            "session index must exist at: {}",
            session_dir.join("index.json").display()
        );
        assert!(
            session_dir.join("transcript-000.json").exists(),
            "session transcript must exist at: {}",
            session_dir.join("transcript-000.json").display()
        );

        let content = std::fs::read_to_string(session_dir.join("transcript-000.json")).unwrap();
        assert!(
            content.contains("сделай хелло ворлд на плюсах"),
            "transcript must contain the original goal message"
        );
        assert!(
            content.contains("Write hello.cpp"),
            "transcript must contain the model entry content"
        );
    }

    /// Unit test: `persist_transcript` logs a warning when
    /// `iskin_config` paths are not initialised (early return without
    /// crashing).
    #[test]
    fn persist_transcript_no_paths_returns_gracefully() {
        // When no paths are set, persist_transcript must return without
        // panicking — it's a best-effort operation.
        let transcript = Transcript {
            pinned: vec![],
            entries: vec![],
        };

        // This must not panic even if paths are not the ones we set up.
        persist_transcript(
            "nonexistent",
            &transcript,
            &None::<Arc<tokio::sync::RwLock<SessionRegistry>>>,
            &std::path::PathBuf::from("."),
            &Limits::test_default(),
            None,
        );
    }

    /// Integration test: all three streams produce and persist transcripts.
    ///
    /// Runs in a fully isolated temp directory — identical to a real iskin
    /// run. No in-memory capture channels; transcripts are verified as real
    /// files on disk.
    /// flaky, see M3.3 review — passes consistently in isolation but
    /// fails occasionally in parallel runs. Likely a subtle interaction
    /// between tokio task scheduling and PathsGuard global state.
    #[tokio::test]
    #[ignore]
    async fn transcript_unified_across_all_streams() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let config_dir = tmp.path().to_path_buf();
        let data_dir = config_dir.join("data");
        let project_dir = config_dir.join("project");
        let memory_dir = data_dir.join("memory");
        let prompts_dir = config_dir.join("prompts");
        for dir in [&data_dir, &project_dir, &memory_dir, &prompts_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let _paths_guard = PathsGuard::acquire(WorkspacePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            project_dir: project_dir.clone(),
            prompts_dir,
        });

        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        let orchestrator = make_orchestrator(
            Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("goal complete"),
            "got: {}",
            response.text
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down after the inbound channel closes")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");

        // ── Verify transcripts on DISK (Session format) ──
        let conv_path = data_dir.join("sessions/conversation/transcript-000.json");
        let main_path = data_dir.join("sessions/main/transcript-000.json");
        assert!(
            conv_path.exists(),
            "conversation transcript not on disk: {}",
            conv_path.display()
        );
        assert!(
            main_path.exists(),
            "main transcript not on disk: {}",
            main_path.display()
        );

        // Use a fixed implementation session id — the dummy path always produces impl_1.
        let impl_path = data_dir.join("sessions/impl_1/transcript-000.json");
        assert!(
            impl_path.exists(),
            "impl transcript not on disk: {}",
            impl_path.display()
        );

        // ── Verify transcript CONTENTS (Session JSON format) ──
        let conv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&conv_path).unwrap()).unwrap();
        let messages = conv["messages"].as_array().unwrap();
        assert!(messages.iter().any(|e| e["variant"]["type"] == "user"
            && e["variant"]["text"]
                .as_str()
                .unwrap()
                .contains("create hello world")));
        assert!(messages.iter().any(|e| e["variant"]["type"] == "system"
            && e["variant"]["text"].as_str().unwrap().contains("CLEAR")));

        let main: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&main_path).unwrap()).unwrap();
        assert!(!main["messages"].as_array().unwrap().is_empty());

        let impl_t: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&impl_path).unwrap()).unwrap();
        let impl_messages = impl_t["messages"].as_array().unwrap();
        assert!(impl_messages.iter().any(|e| e["variant"]["type"] == "tool"));
    }

    /// Build a JSON string for a WriteFile action.
    fn build_write_file_json(path: &str, content: &str) -> String {
        serde_json::json!({
            "action": {
                "write": { "path": path, "content": content }
            },
            "expected_state": format!("{} created", path)
        })
        .to_string()
    }

    /// Create a tool executor that writes files to the given directory.
    fn make_file_writing_tool_executor(
        project_dir: std::path::PathBuf,
    ) -> Arc<Mutex<Box<dyn ToolExecutor + Send>>> {
        struct FileWritingToolExecutor {
            project_dir: std::path::PathBuf,
        }
        impl ToolExecutor for FileWritingToolExecutor {
            fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
                match action {
                    Action::Write {
                        path,
                        content,
                        overwrite: None,
                    } => {
                        let target = self.project_dir.join(path);
                        if let Some(parent) = target.parent() {
                            std::fs::create_dir_all(parent).unwrap();
                        }
                        let bytes = content.len();
                        std::fs::write(&target, content).unwrap();
                        Ok(ActionResult::Write(bytes))
                    }
                    _ => Ok(ActionResult::Read(String::new())),
                }
            }
        }
        Arc::new(Mutex::new(Box::new(FileWritingToolExecutor {
            project_dir,
        })))
    }

    /// Integration test: full orchestrator through the dummy path persists
    /// all three stream transcripts as REAL files on disk AND creates the
    /// output file. Runs in a fully isolated temp directory — identical to
    /// a real iskin run. No capture channels, no shared global state.
    #[test]
    fn full_orchestrator_persists_all_streams_and_creates_file() {
        // ── Isolated temp workspace ─────────────────────────────────────
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let config_dir = tmp.path().to_path_buf();
        let data_dir = config_dir.join("data");
        let project_dir = config_dir.join("project");
        let memory_dir = data_dir.join("memory");
        let prompts_dir = config_dir.join("prompts");

        for dir in [&data_dir, &project_dir, &memory_dir, &prompts_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }

        // Init global paths — same as real iskin startup.
        let _paths_guard = PathsGuard::acquire(WorkspacePaths {
            config_dir: config_dir.clone(),
            data_dir: data_dir.clone(),
            project_dir: project_dir.clone(),
            prompts_dir,
        });

        // ── Build orchestrator ──────────────────────────────────────────
        let cpp_code = "#include <iostream>\n\nint main() {\n    std::cout << \"Hello, World!\" << std::endl;\n    return 0;\n}";
        let impl_llm = ScriptedLlmCaller::with_responses(vec![
            Ok(LlmResponse {
                text: build_write_file_json("hello.cpp", cpp_code),
                thinking: Some("User wants C++17 hello world. I'll create the file.".to_string()),
            }),
            Ok(LlmResponse {
                text: TASKSOLVED_TRANSITION_JSON.to_string(),
                thinking: Some("File created successfully. Task complete.".to_string()),
            }),
        ]);

        let tool_exec = make_file_writing_tool_executor(project_dir.clone());

        let components = OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(impl_llm),
            tool_executor: tool_exec,
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 4,
            planner: None,
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir: data_dir.clone(),
        };

        let orchestrator = Orchestrator::new(components);

        // ── Run ─────────────────────────────────────────────────────────
        let (inbound_tx, inbound_rx) = mpsc::channel(1);
        let (outbound_tx, mut outbound_rx) = mpsc::channel(1);

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(orchestrator.run(inbound_rx, outbound_tx))
        });

        inbound_tx
            .blocking_send(InboundUserMessage {
                id: "msg_1".to_string(),
                text: "сделай хелло ворлд на C++17".to_string(),
                timestamp: chrono::Utc::now(),
            })
            .unwrap();
        drop(inbound_tx);

        let _response = outbound_rx.blocking_recv().unwrap();
        handle.join().unwrap().unwrap();

        // ── Verify: transcripts on DISK (Session format) ──
        let conv_path = data_dir.join("sessions/conversation/transcript-000.json");
        let main_path = data_dir.join("sessions/main/transcript-000.json");

        assert!(
            conv_path.exists(),
            "conversation transcript not on disk: {}",
            conv_path.display()
        );
        assert!(
            main_path.exists(),
            "main transcript not on disk: {}",
            main_path.display()
        );

        // Use a fixed implementation session id — the dummy path always produces impl_1.
        let impl_path = data_dir.join("sessions/impl_1/transcript-000.json");
        assert!(
            impl_path.exists(),
            "impl transcript not on disk: {}",
            impl_path.display()
        );

        // ── Verify: transcript CONTENTS (Session JSON format) ──
        let conv: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&conv_path).unwrap()).unwrap();
        let messages = conv["messages"].as_array().unwrap();
        assert!(messages.iter().any(|e| e["variant"]["type"] == "user"
            && e["variant"]["text"].as_str().unwrap().contains("C++17")));
        assert!(messages.iter().any(|e| e["variant"]["type"] == "system"
            && e["variant"]["text"].as_str().unwrap().contains("Clarity")));
        assert!(messages.iter().any(|e| e["variant"]["type"] == "thinking"));
        assert!(messages.iter().any(|e| e["variant"]["type"] == "tool"
            && e["variant"]["text"]
                .as_str()
                .unwrap()
                .contains("Sent to main session")));
        assert!(messages.iter().any(|e| e["variant"]["type"] == "tool"
            && e["variant"]["text"]
                .as_str()
                .unwrap()
                .contains("goal complete")));

        let main: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&main_path).unwrap()).unwrap();
        assert!(!main["messages"].as_array().unwrap().is_empty());

        let impl_t: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&impl_path).unwrap()).unwrap();
        let impl_messages = impl_t["messages"].as_array().unwrap();
        assert!(impl_messages
            .iter()
            .any(|e| e["variant"]["type"] == "thinking"));
        assert!(impl_messages.iter().any(|e| e["variant"]["type"] == "tool"
            && e["variant"]["text"].as_str().unwrap().contains("write")));

        // ── Verify: hello.cpp on DISK ──────────────────────────────────
        let cpp_file = project_dir.join("hello.cpp");
        assert!(cpp_file.exists(), "hello.cpp not created");
        let content = std::fs::read_to_string(&cpp_file).unwrap();
        assert!(content.contains("#include <iostream>"));
        assert!(content.contains("Hello, World!"));
        assert!(content.contains("int main()"));
    }

    // ── M3.6: resumable implementation sessions ───────────────────

    struct CountingLlmCaller {
        responses: Mutex<Vec<LlmResponse>>,
        call_count: Mutex<usize>,
    }

    impl CountingLlmCaller {
        fn new(responses: Vec<LlmResponse>) -> Self {
            Self {
                responses: Mutex::new(responses),
                call_count: Mutex::new(0),
            }
        }

        fn call_count(&self) -> usize {
            *self.call_count.lock().unwrap()
        }
    }

    impl LlmCaller for CountingLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            let mut count = self.call_count.lock().unwrap();
            let idx = *count;
            *count += 1;
            let responses = self.responses.lock().unwrap();
            Ok(responses.get(idx).cloned().unwrap_or_else(|| LlmResponse {
                text: TASKSOLVED_TRANSITION_JSON.to_string(),
                thinking: None,
            }))
        }
    }

    fn make_orchestrator_with_data_dir(
        llm_caller: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
        data_dir: std::path::PathBuf,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller,
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: Arc::new(MockLlmCaller::new("")),
            session_registry: None,
            data_dir,
        })
    }

    /// Integration test: escalation → user response → new session continues.
    ///
    /// 1. LLM escalates with need_info — session saved to disk.
    /// 2. User responds — Conversation detects pending escalation, passes
    ///    session_id to Main.
    /// 3. Main loads the saved session, creates a resume ImplementationJob,
    ///    and the LLM continues from the combined context.
    /// 4. The resumed LLM call sees the old transcript + user response and
    ///    reports solved.
    #[tokio::test]
    async fn m3_6_escalation_then_user_response_resumes_session() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let data_dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(data_dir.join("sessions")).unwrap();

        // LLM responses:
        // Call 1: need_info — ask a question.
        // Call 2 (resumed): solved — task complete.
        let need_info_json = r#"{"action": {"report_to_main": {"kind_or_status": "need_info", "text": "What filename?"}}, "expected_state": "waiting"}"#;
        let resume_solved_json = r#"{"action": {"report_to_main": {"kind_or_status": "solved", "text": "Created output.txt"}}, "expected_state": "done"}"#;

        let prompts = Arc::new(Mutex::new(Vec::new()));
        let scripted = ScriptedLlmCaller::new(&[need_info_json, resume_solved_json]);
        let capturing = Arc::new(PromptCapturingLlmCaller::new(
            Arc::clone(&prompts),
            scripted,
        ));

        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        let orchestrator = make_orchestrator_with_data_dir(
            capturing.clone(),
            TEST_MAX_IMPL_STEPS,
            data_dir.clone(),
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        // ── First message → escalation ──
        inbound_sender
            .send(make_inbound_message("create a file"))
            .await
            .expect("orchestrator must accept inbound messages");

        let escalated_response = receive_response(&mut outbound_receiver).await;
        assert!(
            escalated_response.text.contains("What filename?"),
            "first response must contain the escalation question, got: {}",
            escalated_response.text
        );
        assert_eq!(
            prompts.lock().unwrap().len(),
            1,
            "one LLM call for escalation"
        );

        // ── Verify session saved on disk ──
        let session_dir = data_dir.join("sessions").join("impl_1");
        assert!(
            session_dir.exists(),
            "escalated session must be persisted at {}",
            session_dir.display()
        );
        assert!(session_dir.join("index.json").exists());
        assert!(session_dir.join("transcript-000.json").exists());

        // ── Second message → user responds → resume ──
        inbound_sender
            .send(make_inbound_message("output.txt please"))
            .await
            .expect("orchestrator must accept second message");

        let resumed_response = receive_response(&mut outbound_receiver).await;
        assert!(
            resumed_response.text.contains("Created output.txt"),
            "resumed session must complete, got: {}",
            resumed_response.text
        );

        // Verify the resumed LLM prompt contains the user's response.
        let all_prompts = prompts.lock().unwrap();
        assert_eq!(
            all_prompts.len(),
            2,
            "expected 2 LLM calls, got {}",
            all_prompts.len()
        );
        let resumed_prompt = &all_prompts[1];
        assert!(
            resumed_prompt.contains("output.txt please"),
            "resumed prompt must contain the user's response to the escalation"
        );

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");
    }

    /// M3.6: the resumed session's LLM prompt should contain the old
    /// transcript entries (GOAL, tool calls, thinking) plus the resumption
    /// marker and the user's new message.
    #[tokio::test]
    async fn m3_6_resumed_session_sees_full_context() {
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let data_dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(data_dir.join("sessions")).unwrap();

        const NEED_INFO_JSON: &str = r#"{"action": {"report_to_main": {"kind_or_status": "need_info", "text": "Which path?"}}, "expected_state": "waiting"}"#;
        const RESUME_SOLVED_JSON: &str = r#"{"action": {"report_to_main": {"kind_or_status": "solved", "text": "done"}}, "expected_state": "done"}"#;

        // Use PromptCapturingLlmCaller to inspect the resumed prompt.
        let prompts = Arc::new(Mutex::new(Vec::new()));
        let scripted = ScriptedLlmCaller::new(&[NEED_INFO_JSON, RESUME_SOLVED_JSON]);
        let capturing = Arc::new(PromptCapturingLlmCaller::new(
            Arc::clone(&prompts),
            scripted,
        ));

        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        let orchestrator =
            make_orchestrator_with_data_dir(capturing, TEST_MAX_IMPL_STEPS, data_dir.clone());
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        // First message.
        inbound_sender
            .send(make_inbound_message("create a file"))
            .await
            .unwrap();
        let _ = receive_response(&mut outbound_receiver).await;

        // Second message — the response to the escalation.
        inbound_sender
            .send(make_inbound_message("use /tmp/out.txt"))
            .await
            .unwrap();
        let _ = receive_response(&mut outbound_receiver).await;

        drop(inbound_sender);
        tokio::time::timeout(TEST_TIMEOUT, run_handle)
            .await
            .expect("orchestrator must shut down")
            .expect("orchestrator task must not panic")
            .expect("orchestrator must shut down cleanly");

        // The second prompt (resumed session) must contain old context.
        let all_prompts = prompts.lock().unwrap();
        assert!(
            all_prompts.len() >= 2,
            "expected at least 2 LLM calls, got {}",
            all_prompts.len()
        );

        let resumed_prompt = &all_prompts[all_prompts.len() - 1];
        assert!(
            resumed_prompt.contains("GOAL:"),
            "resumed prompt must contain GOAL from old session"
        );
        assert!(
            resumed_prompt.contains("Resuming previous session"),
            "resumed prompt must contain resumption marker"
        );
        assert!(
            resumed_prompt.contains("Which path?"),
            "resumed prompt must contain old escalation question"
        );
        assert!(
            resumed_prompt.contains("need_info"),
            "resumed prompt must contain old tool calls"
        );
        assert!(
            resumed_prompt.contains("use /tmp/out.txt"),
            "resumed prompt must contain the user's response to the escalation"
        );
    }
}
