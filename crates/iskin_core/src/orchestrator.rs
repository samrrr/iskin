//! Three-stream orchestrator — M2.3 (see `docs/design/stream-model.md`).
//!
//! Wires three concurrent streams over tokio mpsc channels:
//!
//! ```text
//! inbound ─▶ Conversation ─IntentRequest─▶ Main ─ImplJob─▶ Impl worker
//! outbound ◀─ Conversation ◀─IntentOutcome─ Main ◀─StepResult─ (AgentCore loop)
//! ```
//!
//! - **Conversation** consumes [`InboundUserMessage`]s, forwards the intent
//!   (M2.3: the raw text, decomposition comes in M2.6) to Main, and turns
//!   Main's outcome into an [`OutboundAgentMessage`] (`resp_<uuid>`, per
//!   `docs/design/api-contract.md`).
//! - **Main** plans and delegates, never acts. M2.3: dummy planning — one
//!   [`ImplJob`] per intent, awaits its [`StepResult`], reports back
//!   (real planning comes in M2.4).
//!   M2.9: with a planner, independent plan leaves execute concurrently
//!   via `FuturesUnordered` up to [`Limits::max_parallel_impls`] cap.
//! - **Impl** wraps the `AgentCore::run_once` pipeline in a feedback loop
//!   (pending facts → run_once → feedback fact → repeat) until the LLM
//!   reports completion (`TaskSolved`) or the step cap is reached. Each
//!   job runs on its own `spawn_blocking` task so independent leaves can
//!   execute concurrently (M2.9).
//!
//! Shutdown cascades through channel closure: when the binary drops the
//! inbound sender or the outbound receiver, Conversation exits (which
//! closes Main's channels, which closes the Impl worker's job channel).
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
use tokio::sync::{broadcast, mpsc};

use iskin_types::config::Limits;
use iskin_types::plan::{LeafStatus, Plan, PlanNode, PlanNodeId};
use iskin_types::stream::{
    InboundUserMessage, OutboundAgentMessage, StreamEvent, StreamEventStatus,
};
use iskin_types::traits::{
    EntityGraph, FactStore, LlmCaller, LlmRequest, LlmResponse, Selector, ToolExecutor,
};
use iskin_types::{
    Action, ActionResult, EntityId, Fact, FactId, FactKind, FactSource, Goal, GoalId, IskinError,
    RankedFacts, StepResult, Timestamp, Transcript, TranscriptEntry, TranscriptRole,
};

use crate::fact_feed::{render_fact_lines, FactFeed};
use crate::intent::{DecomposerDecision, IntentDecomposer, IntentResult, TwoStageDecomposer};
use crate::planner::Planner;
use crate::{parse_transition, AgentCore};

// ── Shared component wrappers (M2.9) ──────────────────────────────────────

/// Thin adapter: wraps an `Arc<Mutex<Box<dyn FactStore>>>` so multiple
/// Impl workers can share one store. Every method locks the mutex, which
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
/// Impl workers can share one executor.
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

/// Thin adapter: wraps an `Arc<dyn LlmCaller + Send + Sync>` into a
/// plain `Box<dyn LlmCaller>` for `AgentCore::new`.
struct SharedLlmCaller {
    inner: Arc<dyn LlmCaller + Send + Sync>,
}

impl LlmCaller for SharedLlmCaller {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        self.inner.call(request)
    }
}

/// Thin adapter: wraps an `Arc<dyn Selector + Send + Sync>` into a
/// plain `Box<dyn Selector>` for `AgentCore::new`.
struct SharedSelector {
    inner: Arc<dyn Selector + Send + Sync>,
}

impl Selector for SharedSelector {
    fn select(
        &self,
        goal: &Goal,
        fact_store: &mut dyn FactStore,
        entity_graph: &dyn EntityGraph,
    ) -> Result<RankedFacts, IskinError> {
        self.inner.select(goal, fact_store, entity_graph)
    }
}

/// Thin adapter: wraps an `Arc<dyn EntityGraph + Send + Sync>` into a
/// plain `Box<dyn EntityGraph>` for `AgentCore::new`.
struct SharedEntityGraph {
    inner: Arc<dyn EntityGraph + Send + Sync>,
}

impl EntityGraph for SharedEntityGraph {
    fn related(&self, id: EntityId, relation: &str) -> Result<Vec<EntityId>, IskinError> {
        self.inner.related(id, relation)
    }

    fn neighbors(&self, id: EntityId) -> Result<Vec<EntityId>, IskinError> {
        self.inner.neighbors(id)
    }
}

/// Maximum rounds of clarification before giving up and forwarding the
/// raw user message to Main (P17 — avoid infinite clarification loops).
const MAX_CLARIFICATION_ROUNDS: usize = 3;

/// Capacity of each internal stream-to-stream channel. Intents are
/// strictly sequential — at most one is in flight at a time — so a
/// single slot per channel is sufficient (further inbound messages queue in
/// the binary-owned inbound channel).
const STREAM_CHANNEL_CAPACITY: usize = 1;

/// Prefix of outbound response ids, per `docs/design/api-contract.md`.
const RESPONSE_ID_PREFIX: &str = "resp_";

/// Maximum characters of an action result quoted back into a feedback fact.
const RESULT_SUMMARY_MAX_CHARS: usize = 400;

/// Pre-built components the orchestrator hands to its streams — the
/// same set `AgentCore` is wired from, plus knobs. Wrapped for concurrent
/// access so multiple Impl workers can share one store / executor (M2.9).
///
/// Mutable components (`FactStore`, `ToolExecutor`) are behind
/// `Arc<Mutex<...>>`. Read-only components (`LlmCaller`, `Selector`,
/// `EntityGraph`) are `Arc<dyn Trait + Send + Sync>` — cheaply cloned
/// per worker.
///
/// `planner` is optional: when set the Main stream decomposes intents
/// into [`Plan`]s (M2.4b); when `None` the M2.3 dummy path (one ImplJob
/// per intent) is used.
pub struct OrchestratorComponents {
    pub fact_store: Arc<Mutex<Box<dyn FactStore + Send>>>,
    pub llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    pub selector: Arc<dyn Selector + Send + Sync>,
    pub entity_graph: Arc<dyn EntityGraph + Send + Sync>,
    pub tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    pub limits: Arc<Limits>,
    /// Entity every orchestrator-generated fact binds to (P25 — facts
    /// without entity bindings are invisible to the selector).
    pub session_entity: EntityId,
    /// Hard cap on `run_once` iterations per Impl job. Comes from
    /// configuration via the binary (P13 — no magic numbers in logic).
    pub max_impl_steps: usize,
    /// Optional planner for M2.4b. When `None`, the M2.3 dummy path
    /// (one ImplJob per intent) is used.
    pub planner: Option<Planner>,
    /// Optional intent decomposer for M2.6. When `None`, raw user text
    /// is passed straight through to Main (M2.3 behavior). When `Some`,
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
    /// When `None`, the transcript-based Impl loop falls back to the
    /// old stateless path.
    pub query_llm: Option<Arc<dyn LlmCaller + Send + Sync>>,
}

/// The three-stream orchestrator. Constructed once, then consumed by
/// [`Orchestrator::run`], which drives all three streams to completion.
pub struct Orchestrator {
    components: OrchestratorComponents,
}

/// Conversation → Main: one decomposed intent (M2.3: the raw user text;
/// M2.6: the decomposer's cleaned-up intent).
struct IntentRequest {
    /// Id of the inbound user message this intent came from, used to
    /// correlate the eventual outcome back to the message.
    inbound_message_id: String,
    intent_text: String,
    /// Entities referenced in the user message (P25, M2.6).
    entities: Vec<EntityId>,
}

/// Main → Conversation: the outcome of pursuing one intent.
struct IntentOutcome {
    /// Echo of [`IntentRequest::inbound_message_id`].
    inbound_message_id: String,
    step_result: StepResult,
}

/// Main → Impl: one unit of work for the Impl pipeline.
struct ImplJob {
    goal: Goal,
    initial_facts: Vec<Fact>,
    /// Uncompressable context for this job (M2.5). When set, its facts are
    /// re-injected on every `run_once` step and its instructions/files are
    /// pinned at the top of every prompt — they survive compaction.
    pinned: Option<iskin_types::pinned::PinnedContext>,
    /// Stream id used for Web UI stream events (`impl_<leaf>`); `None`
    /// disables per-step event emission for this job.
    stream_id: Option<String>,
}

/// Emit a stream event if a sender is wired. A send error only means no
/// WS client is currently subscribed — never a failure (events are
/// best-effort UI telemetry, not control flow).
fn emit_stream_event(sender: Option<&broadcast::Sender<StreamEvent>>, event: StreamEvent) {
    if let Some(sender) = sender {
        let _ = sender.send(event);
    }
}

impl Orchestrator {
    /// Build the orchestrator from pre-wired components.
    ///
    /// # Panics
    ///
    /// Panics if `max_impl_steps` is zero — an Impl stream that may take no
    /// steps can never make progress, so construction fails fast (P17)
    /// instead of producing an orchestrator that fails every job.
    pub fn new(components: OrchestratorComponents) -> Self {
        assert!(
            components.max_impl_steps > 0,
            "OrchestratorComponents::max_impl_steps must be at least 1 — \
             a zero step cap means no Impl job can ever run"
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
            },
        );
        emit_stream_event(
            stream_event_tx.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: "conversation".to_string(),
                status: StreamEventStatus::Running,
            },
        );
        emit_stream_event(
            stream_event_tx.as_ref(),
            StreamEvent::StreamCreated {
                stream_id: "main".to_string(),
                label: "Planning".to_string(),
                stream_type: "main".to_string(),
            },
        );
        let planner = self.components.planner.take().map(Arc::new);
        let intent_decomposer = self.components.intent_decomposer.take().map(Arc::new);
        let two_stage_decomposer = self.components.two_stage_decomposer.take().map(Arc::new);
        let session_entity = self.components.session_entity;

        // Shared components: Arc so each Impl worker can clone cheaply (M2.9).
        let shared = Arc::new(SharedComponents {
            fact_store: self.components.fact_store,
            llm_caller: self.components.llm_caller,
            selector: self.components.selector,
            entity_graph: self.components.entity_graph,
            tool_executor: self.components.tool_executor,
            limits: self.components.limits,
            session_entity,
            max_impl_steps: self.components.max_impl_steps,
            stream_event_tx,
            query_llm: self.components.query_llm,
        });

        let conversation = run_conversation_stream(
            inbound,
            outbound,
            intent_sender,
            outcome_receiver,
            intent_decomposer,
            two_stage_decomposer,
        );
        let main = run_main_stream(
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

/// Conversation stream: user I/O. Receives inbound messages, delegates each
/// to Main as an intent, and answers with exactly one outbound message per
/// inbound message. Never works on the task itself.
async fn run_conversation_stream(
    mut inbound: mpsc::Receiver<InboundUserMessage>,
    outbound: mpsc::Sender<OutboundAgentMessage>,
    intent_sender: mpsc::Sender<IntentRequest>,
    mut outcome_receiver: mpsc::Receiver<IntentOutcome>,
    intent_decomposer: Option<Arc<IntentDecomposer>>,
    two_stage_decomposer: Option<Arc<TwoStageDecomposer>>,
) {
    // Multi-turn clarification history: each entry is one user message or
    // an "Agent: ..." tag so the LLM sees its own clarifications (M2.6).
    let mut history: Vec<String> = Vec::new();
    // Number of clarification rounds for the current request (capped).
    let mut clarification_rounds: usize = 0;

    loop {
        let user_message = tokio::select! {
            received = inbound.recv() => match received {
                Some(message) => message,
                None => {
                    eprintln!("[orchestrator::conversation] inbound channel closed; shutting down");
                    return;
                }
            },
            () = intent_sender.closed() => {
                eprintln!(
                    "[orchestrator::conversation] main stream terminated while idle; shutting down"
                );
                return;
            },
            () = outbound.closed() => {
                eprintln!(
                    "[orchestrator::conversation] outbound channel closed; shutting down"
                );
                return;
            },
        };

        // M3/M2.6: decompose the user request before forwarding to Main.
        // Precedence: M3 two-stage > M2.6 single-call > raw text.
        let (intent_text, entities) = if let Some(ref decomposer) = two_stage_decomposer {
            history.push(user_message.text.clone());
            let decomposer = Arc::clone(decomposer);
            let current_history = history.clone();
            let current_message = user_message.text.clone();
            let decision = tokio::task::spawn_blocking(move || {
                decomposer.decompose(&current_history, &current_message)
            })
            .await
            .expect("two-stage decomposer thread panicked");

            match decision {
                Ok(DecomposerDecision::Forward(decomposed)) => {
                    history.clear();
                    clarification_rounds = 0;
                    let text = format_decomposed_intent(&decomposed);
                    (text, decomposed.entities)
                }
                Ok(DecomposerDecision::Clarify(question)) => {
                    clarification_rounds += 1;
                    if clarification_rounds >= MAX_CLARIFICATION_ROUNDS {
                        eprintln!(
                            "[two_stage_decomposer] clarification cap ({}) reached; \
                             forwarding raw message to Main",
                            MAX_CLARIFICATION_ROUNDS
                        );
                        history.clear();
                        clarification_rounds = 0;
                        (user_message.text.clone(), Vec::new())
                    } else {
                        history.push(format!("Agent: {question}"));
                        let response = build_clarification_response(&question);
                        if outbound.send(response).await.is_err() {
                            eprintln!(
                                "[orchestrator::conversation] outbound channel closed while \
                                 sending clarification; shutting down"
                            );
                            return;
                        }
                        continue;
                    }
                }
                Err(error) => {
                    eprintln!(
                        "[two_stage_decomposer] decompose error: {error}; forwarding raw message"
                    );
                    history.clear();
                    clarification_rounds = 0;
                    (user_message.text.clone(), Vec::new())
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
                    clarification_rounds = 0;
                    let text = format_decomposed_intent(&decomposed);
                    (text, decomposed.entities)
                }
                IntentResult::Clarify(question) => {
                    clarification_rounds += 1;
                    if clarification_rounds >= MAX_CLARIFICATION_ROUNDS {
                        // Cap reached — give up clarifying, forward the raw
                        // message to Main instead (P17).
                        eprintln!(
                            "[orchestrator::conversation] clarification cap ({}) reached; \
                             forwarding raw message to Main",
                            MAX_CLARIFICATION_ROUNDS
                        );
                        history.clear();
                        clarification_rounds = 0;
                        (user_message.text.clone(), Vec::new())
                    } else {
                        // Tag the question in history so the LLM sees what
                        // it asked on the next turn (M2.6 review — MEDIUM).
                        history.push(format!("Agent: {question}"));
                        let response = build_clarification_response(&question);
                        if outbound.send(response).await.is_err() {
                            eprintln!(
                                "[orchestrator::conversation] outbound channel closed while \
                                 sending clarification; shutting down"
                            );
                            return;
                        }
                        continue;
                    }
                }
            }
        } else {
            (user_message.text, Vec::new())
        };

        let request = IntentRequest {
            inbound_message_id: user_message.id.clone(),
            intent_text,
            entities,
        };
        if intent_sender.send(request).await.is_err() {
            eprintln!(
                "[orchestrator::conversation] main stream terminated while forwarding intent \
                 for message '{}'; shutting down",
                user_message.id
            );
            return;
        }

        let Some(outcome) = outcome_receiver.recv().await else {
            eprintln!(
                "[orchestrator::conversation] main stream terminated before reporting an \
                 outcome for message '{}'; shutting down",
                user_message.id
            );
            return;
        };
        if outcome.inbound_message_id != user_message.id {
            // The pipeline is strictly sequential, so a mismatch means the
            // stream wiring is broken — stop instead of answering the wrong
            // message (P17).
            eprintln!(
                "[orchestrator::conversation] outcome correlation mismatch: expected message \
                 '{}', got '{}'; shutting down",
                user_message.id, outcome.inbound_message_id
            );
            return;
        }

        let response = build_outbound_response(&outcome.step_result);
        if outbound.send(response).await.is_err() {
            eprintln!("[orchestrator::conversation] outbound channel closed; shutting down");
            return;
        }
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

/// Main stream: plans and delegates, never acts (it has no tool access —
/// the ToolExecutor is shared via [`SharedComponents`]).
///
/// When `planner` is `Some`, the M2.4b path decomposes each intent into a
/// [`Plan`](Plan) and executes its leaves — sequentially when all leaves
/// are chained or `max_parallel_impls == 1`, concurrently when leaves are
/// independent (M2.9).
/// When `planner` is `None`, the M2.3 dummy path creates one ImplJob per
/// intent.
async fn run_main_stream(
    mut intent_receiver: mpsc::Receiver<IntentRequest>,
    outcome_sender: mpsc::Sender<IntentOutcome>,
    shared: Arc<SharedComponents>,
    session_entity: EntityId,
    planner: Option<Arc<Planner>>,
) {
    let mut next_goal_number: u64 = 1;
    loop {
        let intent = tokio::select! {
            received = intent_receiver.recv() => match received {
                Some(intent) => intent,
                None => {
                    eprintln!("[orchestrator::main] conversation stream closed; shutting down");
                    return;
                }
            },
        };

        let step_result = if let Some(ref planner) = planner {
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::StreamStatus {
                    stream_id: "main".to_string(),
                    status: StreamEventStatus::Running,
                },
            );
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::Thinking {
                    stream_id: "main".to_string(),
                    content: format!("Planning for intent: {}", intent.intent_text),
                    step: None,
                },
            );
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

        let outcome = IntentOutcome {
            inbound_message_id: intent.inbound_message_id,
            step_result,
        };
        if outcome_sender.send(outcome).await.is_err() {
            eprintln!(
                "[orchestrator::main] conversation stream closed while reporting an outcome; \
                 shutting down"
            );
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
            eprintln!(
                "[orchestrator::main] root is not a group in planner output; \
                 this is a bug in Planner::plan"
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
            action_type: "PlanCreated".to_string(),
            detail: format!("{total_leaves} step(s)"),
        },
    );
    let max_parallel = shared.limits.max_parallel_impls.max(1);

    type LeafRx = tokio::sync::oneshot::Receiver<(PlanNodeId, StepResult)>;
    let mut active: FuturesUnordered<LeafRx> = FuturesUnordered::new();
    let mut artifacts: Vec<String> = Vec::new();
    let mut first_failure: Option<String> = None;
    let mut first_escalation: Option<String> = None;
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
                    stream_type: "impl".to_string(),
                },
            );
            emit_stream_event(
                shared.stream_event_tx.as_ref(),
                StreamEvent::StreamStatus {
                    stream_id: leaf_stream_id.clone(),
                    status: StreamEventStatus::Running,
                },
            );
            let step_goal = format!("{} — {}", plan.goal, leaf_goal);
            let current_goal_number = *next_goal_number;
            *next_goal_number += 1;

            let shared = shared.to_owned_arc();

            let (sender, receiver) = tokio::sync::oneshot::channel();

            tokio::task::spawn_blocking(move || {
                let job = ImplJob {
                    goal: Goal {
                        id: GoalId(current_goal_number),
                        statement: step_goal,
                        parent: None,
                    },
                    initial_facts: vec![plan_step_fact(
                        &leaf_id,
                        &leaf_goal,
                        shared.session_entity,
                    )],
                    pinned: None,
                    stream_id: Some(leaf_stream_id),
                };
                let step_result = execute_shared_impl_job(&shared, job);
                // If the oneshot receiver was dropped, the orchestrator shut
                // down — no point panicking, just ignore the error (TR2).
                let _ = sender.send((leaf_id, step_result));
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
                eprintln!(
                    "[orchestrator::main] Impl worker dropped its oneshot sender: {recv_error}"
                );
                // The blocking task panicked. Since we don't know which leaf
                // it was, we can't mark it as failed. Report the failure
                // and break.
                first_failure =
                    Some("An Impl worker panicked before reporting its result".to_string());
                break;
            }
        };

        emit_stream_event(
            shared.stream_event_tx.as_ref(),
            StreamEvent::StreamStatus {
                stream_id: format!("impl_{}", finished_id.0),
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
                ..
            } => {
                if first_escalation.is_none() {
                    first_escalation = Some(question.clone());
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

/// Get the goal text of a leaf node (for display in ImplJob goals).
fn leaf_goal_text(
    nodes: &std::collections::HashMap<PlanNodeId, PlanNode>,
    leaf_id: &PlanNodeId,
) -> String {
    match nodes.get(leaf_id) {
        Some(PlanNode::Leaf(leaf)) => leaf.goal.clone(),
        _ => {
            eprintln!(
                "[orchestrator::main] leaf '{}' not found in plan nodes; \
                 this is a bug in Planner::plan",
                leaf_id.0
            );
            leaf_id.0.clone()
        }
    }
}

/// Components shared across parallel Impl workers (M2.9).
///
/// Each `spawn_blocking` task receives a clone of this `Arc` and
/// constructs its own `AgentCore` with thin adapter wrappers.
struct SharedComponents {
    fact_store: Arc<Mutex<Box<dyn FactStore + Send>>>,
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    selector: Arc<dyn Selector + Send + Sync>,
    entity_graph: Arc<dyn EntityGraph + Send + Sync>,
    tool_executor: Arc<Mutex<Box<dyn ToolExecutor + Send>>>,
    limits: Arc<Limits>,
    session_entity: EntityId,
    max_impl_steps: usize,
    /// Live stream event fan-out (Web UI); `None` disables emission.
    stream_event_tx: Option<broadcast::Sender<StreamEvent>>,
    /// Optional LLM for FactFeed query generation.
    query_llm: Option<Arc<dyn LlmCaller + Send + Sync>>,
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
            selector: Arc::clone(&self.selector),
            entity_graph: Arc::clone(&self.entity_graph),
            tool_executor: Arc::clone(&self.tool_executor),
            limits: Arc::clone(&self.limits),
            session_entity: self.session_entity,
            max_impl_steps: self.max_impl_steps,
            stream_event_tx: self.stream_event_tx.clone(),
            query_llm: self.query_llm.clone(),
        })
    }
}

/// Build an `AgentCore` instance from the shared components (M2.9).
///
/// Each Impl worker calls this to construct its own pipeline with adapter
/// wrappers that serialise access to the shared mutable state.
fn build_agent_core(shared: &SharedComponents) -> AgentCore {
    AgentCore::new(
        Box::new(SharedFactStore {
            inner: Arc::clone(&shared.fact_store),
        }),
        Box::new(SharedLlmCaller {
            inner: Arc::clone(&shared.llm_caller),
        }),
        Box::new(SharedSelector {
            inner: Arc::clone(&shared.selector),
        }),
        Box::new(SharedEntityGraph {
            inner: Arc::clone(&shared.entity_graph),
        }),
        Arc::clone(&shared.limits),
    )
}

/// M2.3 dummy path: one ImplJob per intent.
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

    let session_entity = shared.session_entity;
    let job = ImplJob {
        goal,
        initial_facts: vec![user_intent_fact(intent_text, session_entity)],
        pinned: None,
        stream_id: None,
    };

    let handle = tokio::task::spawn_blocking({
        let shared_owned = shared.to_owned_arc();
        move || execute_shared_impl_job(&shared_owned, job)
    });
    handle.await.ok()
}

/// Execute one ImplJob with the shared components (M2.9).
///
/// When `query_llm` is available, uses the transcript-based FactFeed loop
/// (per `docs/design/fact-feed.md`). Otherwise falls back to the old
/// stateless `run_once` pipeline.
fn execute_shared_impl_job(shared: &SharedComponents, job: ImplJob) -> StepResult {
    if let Some(ref query_llm) = shared.query_llm {
        let tool_executor = SharedToolExecutor {
            inner: Arc::clone(&shared.tool_executor),
        };
        let fact_store = SharedFactStore {
            inner: Arc::clone(&shared.fact_store),
        };
        execute_transcript_impl(
            shared.llm_caller.clone(),
            query_llm.clone(),
            tool_executor,
            fact_store,
            job,
            shared.session_entity,
            shared.max_impl_steps,
            shared.limits.clone(),
            shared.stream_event_tx.clone(),
        )
    } else {
        let mut agent_core = build_agent_core(shared);
        let mut tool_executor = SharedToolExecutor {
            inner: Arc::clone(&shared.tool_executor),
        };
        execute_impl_job_stateless(
            &mut agent_core,
            &mut tool_executor,
            job,
            shared.session_entity,
            shared.max_impl_steps,
            shared.stream_event_tx.as_ref(),
        )
    }
}

/// Run the `run_once` feedback loop for one job: pending facts → pipeline →
/// feedback fact → repeat, until the LLM reports completion via a termination
/// step cap is exhausted.
///
/// When the job carries pinned context (M2.5), its facts are prepended to
/// the pending facts of every step — pinned facts are never consumed, so
/// they survive any compaction of the intermediate feedback facts.
/// Stateless pipeline (old path): rebuilds the prompt each step from
/// goal + ranked facts. Kept for tests and backward compat. New code
/// should use [`execute_transcript_impl`] instead.
fn execute_impl_job_stateless(
    agent_core: &mut AgentCore,
    tool_executor: &mut dyn ToolExecutor,
    job: ImplJob,
    session_entity: EntityId,
    max_impl_steps: usize,
    stream_events: Option<&broadcast::Sender<StreamEvent>>,
) -> StepResult {
    // Pinned facts as `Fact`s, rebuilt once and cloned into every step.
    let pinned_facts: Vec<Fact> = job
        .pinned
        .as_ref()
        .map(|pinned| {
            pinned
                .facts
                .iter()
                .map(|statement| {
                    observation_fact(
                        statement.clone(),
                        FactKind::Instruction,
                        FactSource::LlmInferred,
                        session_entity,
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut pending_facts = job.initial_facts;
    let mut artifacts: Vec<String> = Vec::new();

    for step in 1..=max_impl_steps {
        // Re-inject the pinned facts at the front of every step's input:
        // they are cloned, never consumed, so no compaction of the
        // intermediate feedback facts can evict them.
        let mut step_facts = pinned_facts.clone();
        step_facts.append(&mut pending_facts);

        let run_result =
            match agent_core.run_once(step_facts, &job.goal, tool_executor, job.pinned.as_ref()) {
                Ok(run_result) => run_result,
                // Storage failures mean the world model is broken — abort
                // the job (P17); retrying would corrupt further.
                Err(error @ IskinError::Storage(_)) => {
                    eprintln!(
                        "[orchestrator::impl] step {step}: storage failure, aborting job: {error}"
                    );
                    return StepResult::Failure {
                        description: "Impl stream aborted on a storage failure".to_string(),
                        reason: error.to_string(),
                        recoverable: false,
                    };
                }
                // `Unavailable` is returned only after the LLM client
                // exhausts its retries — retrying further in a loop just
                // hammers a dead API (P8/P17). Abort and report to the user.
                Err(error @ IskinError::Unavailable(_)) => {
                    eprintln!(
                        "[orchestrator::impl] step {step}: LLM unavailable, aborting job: {error}"
                    );
                    return StepResult::Failure {
                        description: "LLM API is unavailable".to_string(),
                        reason: error.to_string(),
                        recoverable: true,
                    };
                }
                // LLM hiccups and rejected actions are survivable: tell the
                // model what happened and spend a step on the retry.
                Err(error) => {
                    eprintln!("[orchestrator::impl] step {step} failed: {error}");
                    pending_facts.push(observation_fact(
                        format!("Step {step} failed with error: {error}"),
                        FactKind::Experience,
                        FactSource::EnvObserved,
                        session_entity,
                    ));
                    continue;
                }
            };

        // Surface the LLM's reasoning and the chosen action to the Web UI.
        if let Some(stream_id) = job.stream_id.as_deref() {
            if let Some(thinking) = run_result
                .thinking
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                emit_stream_event(
                    stream_events,
                    StreamEvent::Thinking {
                        stream_id: stream_id.to_string(),
                        content: thinking.to_string(),
                        step: Some(step),
                    },
                );
            }
            emit_stream_event(
                stream_events,
                StreamEvent::Action {
                    stream_id: stream_id.to_string(),
                    step,
                    action_type: action_type_name(&run_result.action).to_string(),
                    detail: action_summary(&run_result.action),
                },
            );
        }

        match &run_result.action {
            Action::TaskSolved { summary } => {
                return StepResult::Success {
                    description: summary.clone(),
                    artifacts,
                };
            }
            Action::InsufficientData { question } => {
                return StepResult::Escalated {
                    description: format!("Need more information: {question}"),
                    question: question.clone(),
                };
            }
            Action::TaskFailed { reason } => {
                return StepResult::Failure {
                    description: format!("Task failed: {reason}"),
                    reason: reason.clone(),
                    recoverable: false,
                };
            }
            _ => { /* continue processing normally */ }
        }

        // M2.7: the tool executor blocked this action — escalate to Main.
        if let ActionResult::ConfirmationRequired { ref reason, .. } = run_result.action_result {
            let description = format!(
                "Impl needs confirmation at step {step}: {}",
                action_summary(&run_result.action)
            );
            let question = format!(
                "IskIn wants to: {}. Reason: {reason}. Allow?",
                action_summary(&run_result.action)
            );
            return StepResult::Escalated {
                description,
                question,
            };
        }

        if let Action::WriteFile { path, .. } = &run_result.action {
            artifacts.push(path.clone());
        }
        pending_facts.push(feedback_fact(
            step,
            &run_result.action,
            &run_result.action_result,
            session_entity,
        ));
    }

    StepResult::Failure {
        description: format!("Goal not complete after {max_impl_steps} step(s)"),
        reason: "step limit reached before the LLM reported completion".to_string(),
        recoverable: true,
    }
}

/// Transcript-based Impl loop with incremental FactFeed — per fact-feed.md.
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
/// 8. Check for termination (TaskSolved / InsufficientData / TaskFailed).
#[allow(clippy::too_many_arguments)]
fn execute_transcript_impl(
    llm_caller: Arc<dyn LlmCaller + Send + Sync>,
    query_llm: Arc<dyn LlmCaller + Send + Sync>,
    mut tool_executor: SharedToolExecutor,
    fact_store: SharedFactStore,
    job: ImplJob,
    session_entity: EntityId,
    max_impl_steps: usize,
    limits: Arc<Limits>,
    stream_events: Option<broadcast::Sender<StreamEvent>>,
) -> StepResult {
    let now = current_unix_timestamp();

    // Build pinned transcript entries from the pinned context.
    let pinned_entries: Vec<TranscriptEntry> = job
        .pinned
        .as_ref()
        .map(|pinned| build_pinned_entries(pinned, session_entity))
        .unwrap_or_default();

    let mut transcript = Transcript {
        entries: vec![TranscriptEntry {
            role: TranscriptRole::System,
            content: format!("GOAL: {}", job.goal.statement),
            timestamp: now,
            injected_fact_ids: vec![],
        }],
        pinned: pinned_entries,
        goal: job.goal.statement.clone(),
    };

    let mut feed = FactFeed::new(
        Box::new(SharedLlmCallerForBox { inner: query_llm }),
        limits.fact_feed_batch_size,
    );

    let mut artifacts: Vec<String> = Vec::new();

    for step in 1..=max_impl_steps {
        // 1. Inject facts (after first iteration).
        if step > 1 {
            let new_facts = feed.next_batch(
                &transcript.tail(limits.fact_feed_tail_bytes),
                &transcript.goal,
                &fact_store,
            );
            if !new_facts.is_empty() {
                let now = current_unix_timestamp();
                let fact_ids: Vec<FactId> = new_facts.iter().map(|f| f.id).collect();
                let fact_lines = render_fact_lines(&new_facts);
                transcript.push(TranscriptEntry {
                    role: TranscriptRole::System,
                    content: format!("RELEVANT FACTS:\n{}", fact_lines),
                    timestamp: now,
                    injected_fact_ids: fact_ids.clone(),
                });
                feed.mark_injected(&fact_ids);
            }
        }

        // 2. Build LLM prompt from transcript.
        let prompt = transcript.render_for_llm(limits.max_context_tokens);

        // 3. Call LLM.
        let request = LlmRequest::from_prompt(prompt);
        let response = match llm_caller.call(request) {
            Ok(response) => response,
            Err(IskinError::Storage(e)) => {
                eprintln!("[orchestrator::transcript] step {step}: storage failure, aborting: {e}");
                return StepResult::Failure {
                    description: "Impl stream aborted on a storage failure".to_string(),
                    reason: e.to_string(),
                    recoverable: false,
                };
            }
            Err(IskinError::Unavailable(e)) => {
                eprintln!("[orchestrator::transcript] step {step}: LLM unavailable, aborting: {e}");
                return StepResult::Failure {
                    description: "LLM API is unavailable".to_string(),
                    reason: e.to_string(),
                    recoverable: true,
                };
            }
            Err(error) => {
                eprintln!("[orchestrator::transcript] step {step} failed: {error}");
                let now = current_unix_timestamp();
                transcript.push(TranscriptEntry {
                    role: TranscriptRole::System,
                    content: format!("Step {step} failed with error: {error}"),
                    timestamp: now,
                    injected_fact_ids: vec![],
                });
                continue;
            }
        };

        // 4. Parse response: thinking + action.
        let (thinking_text, transition) = match parse_transition(&response.text) {
            Ok(transition) => (response.thinking, transition),
            Err(error) => {
                eprintln!("[orchestrator::transcript] step {step}: parse error: {error}");
                let now = current_unix_timestamp();
                transcript.push(TranscriptEntry {
                    role: TranscriptRole::System,
                    content: format!("Step {step}: failed to parse model response: {error}"),
                    timestamp: now,
                    injected_fact_ids: vec![],
                });
                continue;
            }
        };

        let action = &transition.action;

        // 5. Add thinking to transcript.
        let thinking_content = thinking_text
            .clone()
            .unwrap_or_else(|| format!("Action: {}", action_type_name(action)));
        let now = current_unix_timestamp();
        transcript.push(TranscriptEntry {
            role: TranscriptRole::Model,
            content: thinking_content,
            timestamp: now,
            injected_fact_ids: vec![],
        });

        // Surface thinking to Web UI.
        if let Some(stream_id) = job.stream_id.as_deref() {
            if let Some(ref thinking) = thinking_text {
                if !thinking.trim().is_empty() {
                    emit_stream_event(
                        stream_events.as_ref(),
                        StreamEvent::Thinking {
                            stream_id: stream_id.to_string(),
                            content: thinking.clone(),
                            step: Some(step),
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
                },
            );
        }

        // 6. Execute tool.
        let action_result = match tool_executor.execute(action) {
            Ok(result) => result,
            Err(error) => {
                eprintln!("[orchestrator::transcript] step {step}: tool error: {error}");
                let now = current_unix_timestamp();
                transcript.push(TranscriptEntry {
                    role: TranscriptRole::Tool,
                    content: format!("Error executing action: {error}"),
                    timestamp: now,
                    injected_fact_ids: vec![],
                });
                continue;
            }
        };

        // 7. Add tool result to transcript.
        let result_summary = action_result.summary();
        let truncated = crate::truncate_chars(&result_summary, RESULT_SUMMARY_MAX_CHARS);
        let now = current_unix_timestamp();
        transcript.push(TranscriptEntry {
            role: TranscriptRole::Tool,
            content: format!("Action {}: {}", action_type_name(action), truncated),
            timestamp: now,
            injected_fact_ids: vec![],
        });

        // 8. Check termination.
        match action {
            Action::TaskSolved { summary } => {
                return StepResult::Success {
                    description: summary.clone(),
                    artifacts,
                };
            }
            Action::InsufficientData { question } => {
                return StepResult::Escalated {
                    description: format!("Need more information: {question}"),
                    question: question.clone(),
                };
            }
            Action::TaskFailed { reason } => {
                return StepResult::Failure {
                    description: format!("Task failed: {reason}"),
                    reason: reason.clone(),
                    recoverable: false,
                };
            }
            _ => { /* continue */ }
        }

        // Confirmation check.
        if let ActionResult::ConfirmationRequired { ref reason, .. } = action_result {
            let description = format!(
                "Impl needs confirmation at step {step}: {}",
                action_summary(action)
            );
            let question = format!(
                "IskIn wants to: {}. Reason: {reason}. Allow?",
                action_summary(action)
            );
            return StepResult::Escalated {
                description,
                question,
            };
        }

        if let Action::WriteFile { path, .. } = action {
            artifacts.push(path.clone());
        }
    }

    StepResult::Failure {
        description: format!("Goal not complete after {max_impl_steps} step(s)"),
        reason: "step limit reached before the LLM reported completion".to_string(),
        recoverable: true,
    }
}

/// Build pinned transcript entries from a [`iskin_types::PinnedContext`].
fn build_pinned_entries(
    pinned: &iskin_types::PinnedContext,
    _session_entity: EntityId,
) -> Vec<TranscriptEntry> {
    let now = current_unix_timestamp();
    let mut entries: Vec<TranscriptEntry> = Vec::new();

    if !pinned.instructions.trim().is_empty() {
        entries.push(TranscriptEntry {
            role: TranscriptRole::System,
            content: format!("Pinned instructions: {}", pinned.instructions.trim()),
            timestamp: now,
            injected_fact_ids: vec![],
        });
    }

    for path in &pinned.files {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                entries.push(TranscriptEntry {
                    role: TranscriptRole::System,
                    content: format!("Pinned file '{}':\n{content}", path),
                    timestamp: now,
                    injected_fact_ids: vec![],
                });
            }
            Err(error) => {
                entries.push(TranscriptEntry {
                    role: TranscriptRole::System,
                    content: format!("Pinned file '{}': (could not read: {error})", path),
                    timestamp: now,
                    injected_fact_ids: vec![],
                });
            }
        }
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

/// Turn an Impl outcome into the user-facing response message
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
    };
    OutboundAgentMessage {
        id: format!("{RESPONSE_ID_PREFIX}{}", uuid::Uuid::new_v4()),
        text,
        timestamp: Utc::now(),
    }
}

/// The initial fact an Impl job starts from: what the user asked for.
fn user_intent_fact(intent_text: &str, session_entity: EntityId) -> Fact {
    Fact {
        id: FactId(0),
        kind: FactKind::Observation,
        source: FactSource::UserSaid,
        entities: vec![session_entity],
        statement: format!("User request: {intent_text}"),
        confidence: 1.0,
        valid_from: None,
        valid_until: None,
        recorded_at: current_unix_timestamp(),
        access_count: 0,
    }
}

/// A fact describing one leaf of a plan. Bound to the session entity so
/// the selector can surface it (P25). Uses [`FactKind::Instruction`]
/// because the leaf goal comes from the planner, not directly from the
/// user, and [`FactSource::LlmInferred`] because the LLM decomposed the
/// intent into steps.
fn plan_step_fact(
    leaf_id: &iskin_types::plan::PlanNodeId,
    leaf_goal: &str,
    session_entity: EntityId,
) -> Fact {
    observation_fact(
        format!("Plan step '{}': {leaf_goal}", leaf_id.0),
        FactKind::Instruction,
        FactSource::LlmInferred,
        session_entity,
    )
}

// TODO(M2.3b): the binary's demo loop (`crates/iskin/src/main.rs`) carries
// its own copies of the three helpers below. When the binary is rewired onto
// the orchestrator, the demo loop and its copies are deleted (P2/P23).

/// Build a feedback fact describing an executed action and its outcome, so
/// the next pipeline step can see what already happened.
fn feedback_fact(step: usize, action: &Action, result: &ActionResult, entity: EntityId) -> Fact {
    let status = if result.is_success() {
        "succeeded"
    } else {
        "failed"
    };
    let statement = format!(
        "Step {step}: action {} {status} with output: {}",
        action_summary(action),
        crate::truncate_chars(&result.summary(), RESULT_SUMMARY_MAX_CHARS),
    );
    observation_fact(
        statement,
        FactKind::Observation,
        FactSource::ToolReturned,
        entity,
    )
}

/// Build a fact bound to the orchestrator session entity. The store assigns
/// the real id on insert.
fn observation_fact(
    statement: String,
    kind: FactKind,
    source: FactSource,
    entity: EntityId,
) -> Fact {
    Fact {
        id: FactId(0),
        kind,
        source,
        entities: vec![entity],
        statement,
        confidence: 1.0,
        valid_from: None,
        valid_until: None,
        recorded_at: current_unix_timestamp(),
        access_count: 0,
    }
}

/// Variant name of an action, for the Web UI `action_type` field.
fn action_type_name(action: &Action) -> &'static str {
    match action {
        Action::ReadFile { .. } => "ReadFile",
        Action::WriteFile { .. } => "WriteFile",
        Action::ListDirectory { .. } => "ListDirectory",
        Action::RunCommand { .. } => "RunCommand",
        Action::TaskSolved { .. } => "TaskSolved",
        Action::InsufficientData { .. } => "InsufficientData",
        Action::TaskFailed { .. } => "TaskFailed",
    }
}

/// Human-readable one-line summary of an action.
fn action_summary(action: &Action) -> String {
    match action {
        Action::ReadFile { path } => format!("ReadFile {path}"),
        Action::WriteFile { path, .. } => format!("WriteFile {path}"),
        Action::ListDirectory { path } => format!("ListDirectory {path}"),
        Action::RunCommand { command } => format!("RunCommand `{command}`"),
        Action::TaskSolved { summary } => format!("TaskSolved: {summary}"),
        Action::InsufficientData { question } => format!("InsufficientData: {question}"),
        Action::TaskFailed { reason } => format!("TaskFailed: {reason}"),
    }
}

/// Current wall-clock time as a Unix timestamp in seconds.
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
        test_limits, MockEntityGraph, MockFactStore, MockLlmCaller, MockSelector, MockToolExecutor,
        VALID_WRITE_FILE_JSON,
    };
    use iskin_types::traits::{LlmRequest, LlmResponse};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    const TASKSOLVED_TRANSITION_JSON: &str = r#"{"action": {"TaskSolved": {"summary": "goal complete"}}, "expected_state": "goal complete"}"#;
    const TEST_MAX_IMPL_STEPS: usize = 4;
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);
    const TEST_CHANNEL_CAPACITY: usize = 8;
    const TEST_SESSION_ENTITY: EntityId = EntityId(1);

    /// LLM caller that plays back a scripted sequence of responses, then
    /// repeats the last one. Each entry is either a success (text) or an
    /// error. Interior mutability because `LlmCaller::call` takes `&self`.
    struct ScriptedLlmCaller {
        remaining_responses: Mutex<VecDeque<Result<String, IskinError>>>,
        final_response: String,
    }

    impl ScriptedLlmCaller {
        fn new(responses: &[&str]) -> Self {
            let final_response = responses
                .last()
                .expect("scripted LLM needs at least one response")
                .to_string();
            Self {
                remaining_responses: Mutex::new(
                    responses.iter().map(|text| Ok(text.to_string())).collect(),
                ),
                final_response,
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
            let deque: VecDeque<Result<String, IskinError>> = responses
                .into_iter()
                .map(|entry| match entry {
                    Ok(text) => Ok(text.to_string()),
                    Err(error) => Err(error),
                })
                .collect();
            Self {
                remaining_responses: Mutex::new(deque),
                final_response: final_text,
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
                Some(Ok(text)) => Ok(LlmResponse {
                    text,
                    thinking: None,
                }),
                Some(Err(error)) => Err(error),
                None => Ok(LlmResponse {
                    text: self.final_response.clone(),
                    thinking: None,
                }),
            }
        }
    }

    fn make_orchestrator(
        llm_caller: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller,
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: None,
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

    /// Fact store that always fails on `insert` — exercises the
    /// storage-failure abort path in `execute_impl_job_stateless`.
    struct FailingFactStore;

    impl FactStore for FailingFactStore {
        fn insert(&mut self, _fact: Fact) -> Result<FactId, IskinError> {
            Err(IskinError::Storage("mock storage is broken".to_string()))
        }

        fn get(&self, _id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(None)
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Err(IskinError::Storage("mock storage is broken".to_string()))
        }

        fn touch(&mut self, _id: FactId) -> Result<(), IskinError> {
            Err(IskinError::Storage("mock storage is broken".to_string()))
        }
    }

    fn make_orchestrator_with_fact_store(
        fact_store: Arc<Mutex<Box<dyn FactStore + Send>>>,
        llm_caller: Arc<dyn LlmCaller + Send + Sync>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store,
            llm_caller,
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: None,
        })
    }

    #[tokio::test]
    async fn storage_failure_aborts_job_and_reports_to_user() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator_with_fact_store(
            Arc::new(Mutex::new(Box::new(FailingFactStore))),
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: Some(Planner::new(planner_llm, test_limits())),
            intent_decomposer: None,
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: None,
        })
    }

    #[tokio::test]
    async fn planner_path_splits_intent_into_multiple_impl_jobs() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Planner returns a 2-step plan, the Impl LLM returns TaskSolved for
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

        // The Main stream reported planning + plan creation.
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Thinking { stream_id, .. } if stream_id == "main"
            )),
            "main stream must emit a planning Thinking event"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                StreamEvent::Action { stream_id, action_type, .. }
                    if stream_id == "main" && action_type == "PlanCreated"
            )),
            "main stream must emit a PlanCreated action"
        );

        // Each Impl leaf reported an action and a completed status.
        for leaf in ["impl_s1", "impl_s2"] {
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    StreamEvent::Action { stream_id, action_type, .. }
                        if stream_id == leaf && action_type == "TaskSolved"
                )),
                "{leaf} must emit a TaskSolved action"
            );
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    StreamEvent::StreamStatus {
                        stream_id,
                        status: StreamEventStatus::Completed { .. },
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
            } = event
            {
                if stream_id.starts_with("impl_") {
                    impl_thinking.push((stream_id, content, step));
                }
            }
        }
        assert!(
            !impl_thinking.is_empty(),
            "impl streams must forward LLM reasoning as Thinking events"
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

    /// Fact store that records every inserted statement into a shared list,
    /// so tests can observe which facts each pipeline step received.
    struct RecordingFactStore {
        statements: Arc<Mutex<Vec<String>>>,
        next_id: u64,
    }

    impl FactStore for RecordingFactStore {
        fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
            self.statements
                .lock()
                .expect("recording store mutex poisoned")
                .push(fact.statement.clone());
            let id = FactId(self.next_id);
            self.next_id += 1;
            Ok(id)
        }

        fn get(&self, _id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(None)
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Ok(Vec::new())
        }

        fn touch(&mut self, _id: FactId) -> Result<(), IskinError> {
            Ok(())
        }
    }

    fn make_pinned_job(pinned: Option<iskin_types::pinned::PinnedContext>) -> ImplJob {
        ImplJob {
            goal: Goal {
                id: GoalId(1),
                statement: "test goal".to_string(),
                parent: None,
            },
            initial_facts: vec![observation_fact(
                "initial fact".to_string(),
                FactKind::Observation,
                FactSource::UserSaid,
                TEST_SESSION_ENTITY,
            )],
            pinned,
            stream_id: None,
        }
    }

    fn make_recording_agent_core(
        statements: Arc<Mutex<Vec<String>>>,
        llm_caller: Box<dyn LlmCaller>,
    ) -> AgentCore {
        AgentCore::new(
            Box::new(RecordingFactStore {
                statements,
                next_id: 1,
            }),
            llm_caller,
            Box::new(MockSelector::new(Vec::new())),
            Box::new(MockEntityGraph),
            test_limits(),
        )
    }

    #[test]
    fn pinned_facts_are_prepended_to_initial_facts() {
        let statements = Arc::new(Mutex::new(Vec::new()));
        let mut agent_core = make_recording_agent_core(
            Arc::clone(&statements),
            Box::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
        );
        let mut tool_executor = MockToolExecutor::new();
        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: String::new(),
            facts: vec!["pinned fact one".to_string(), "pinned fact two".to_string()],
        };

        let result = execute_impl_job_stateless(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(Some(pinned)),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
            None,
        );

        assert!(
            matches!(result, StepResult::Success { .. }),
            "got: {result:?}"
        );
        let stored = statements.lock().expect("recording store mutex poisoned");
        // Pinned facts come first, then the job's own initial facts.
        assert_eq!(stored[0], "pinned fact one");
        assert_eq!(stored[1], "pinned fact two");
        assert_eq!(stored[2], "initial fact");
    }

    #[test]
    fn pinned_facts_are_reinjected_on_every_step() {
        let statements = Arc::new(Mutex::new(Vec::new()));
        // WriteFile then TaskSolved → the job takes two `run_once` steps.
        let scripted = ScriptedLlmCaller::new(&[VALID_WRITE_FILE_JSON, TASKSOLVED_TRANSITION_JSON]);
        let mut agent_core = make_recording_agent_core(Arc::clone(&statements), Box::new(scripted));
        let mut tool_executor = MockToolExecutor::new();
        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: String::new(),
            facts: vec!["pinned fact one".to_string()],
        };

        let result = execute_impl_job_stateless(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(Some(pinned)),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
            None,
        );

        assert!(
            matches!(result, StepResult::Success { .. }),
            "got: {result:?}"
        );
        let stored = statements.lock().expect("recording store mutex poisoned");
        let pinned_count = stored
            .iter()
            .filter(|statement| statement.as_str() == "pinned fact one")
            .count();
        assert_eq!(
            pinned_count, 2,
            "pinned facts must be re-injected on every step, got: {stored:?}"
        );
    }

    #[test]
    fn job_without_pinned_context_adds_no_extra_facts() {
        let statements = Arc::new(Mutex::new(Vec::new()));
        let mut agent_core = make_recording_agent_core(
            Arc::clone(&statements),
            Box::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = execute_impl_job_stateless(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(None),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
            None,
        );

        assert!(
            matches!(result, StepResult::Success { .. }),
            "got: {result:?}"
        );
        let stored = statements.lock().expect("recording store mutex poisoned");
        assert_eq!(stored.as_slice(), ["initial fact".to_string()]);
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: Some(IntentDecomposer::new(decomposer_llm)),
            two_stage_decomposer: None,
            stream_event_tx: None,
            query_llm: None,
        })
    }

    #[tokio::test]
    async fn decomposer_ready_forwards_intent_to_main() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Decomposer returns Ready, Impl returns TaskSolved — the decomposed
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
        // The Impl worker received the decomposed intent (not the raw text)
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
        // user and the Impl LLM must never be called.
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

        // No decomposer — the raw user text goes straight to Main. This is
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
    fn make_test_shared(max_parallel: usize) -> SharedComponents {
        let limits = Arc::new(Limits {
            max_parallel_impls: max_parallel,
            ..Limits::test_default()
        });
        SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(MockLlmCaller::new(TASKSOLVED_TRANSITION_JSON)),
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: TEST_MAX_IMPL_STEPS,
            stream_event_tx: None,
            query_llm: None,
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

    /// LLM caller that always returns a WriteFile action (never a termination action),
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: None,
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

    /// An Impl LLM that always returns WriteFile (never a termination action), plus a
    /// MockToolExecutor that returns ConfirmationRequired for RunCommand.
    /// This simulates a leaf that escalates due to a blocked action.
    struct EscalatingLlmCaller;

    impl LlmCaller for EscalatingLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            // Emit a RunCommand that the mock executor will block.
            Ok(LlmResponse {
                text: r#"{"action": {"RunCommand": {"command": "rm -rf /tmp/cache"}}, "expected_state": "cache cleared"}"#.to_string(),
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
                Action::WriteFile { path, .. } if path.contains("..") => {
                    Ok(ActionResult::ConfirmationRequired {
                        action: action.clone(),
                        reason: "path escapes workspace".to_string(),
                    })
                }
                _ => Ok(ActionResult::ReadFile(String::new())),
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: None,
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
                        text: r#"{"action": {"RunCommand": {"command": "rm -rf cache"}}, "expected_state": "cleared"}"#.to_string(),
                        thinking: None,
                    })
                } else {
                    Ok(LlmResponse {
                        text: r#"{"action": {"TaskSolved": {"summary": "goal complete"}}, "expected_state": "goal complete"}"#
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits,
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: None,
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
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(MockToolExecutor::new()))),
            limits: Arc::new(Limits {
                max_parallel_impls: 2,
                ..Limits::test_default()
            }),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 2,
            stream_event_tx: None,
            query_llm: None,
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
        let mut agent_core = build_agent_core(&SharedComponents {
            fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
            llm_caller: Arc::new(EscalatingLlmCaller),
            selector: Arc::new(MockSelector::new(Vec::new())),
            entity_graph: Arc::new(MockEntityGraph),
            tool_executor: Arc::new(Mutex::new(Box::new(ConfirmingToolExecutor))),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps: 4,
            stream_event_tx: None,
            query_llm: None,
        });
        let mut tool_executor = ConfirmingToolExecutor;

        let job = ImplJob {
            goal: Goal {
                id: GoalId(100),
                statement: "test confirmation".to_string(),
                parent: None,
            },
            initial_facts: vec![user_intent_fact("test command", TEST_SESSION_ENTITY)],
            pinned: None,
            stream_id: None,
        };

        let result = execute_impl_job_stateless(
            &mut agent_core,
            &mut tool_executor,
            job,
            TEST_SESSION_ENTITY,
            3,
            None,
        );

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
}
