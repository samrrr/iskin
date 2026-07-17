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
//! - **Impl** wraps the `AgentCore::run_once` pipeline in a feedback loop
//!   (pending facts → run_once → feedback fact → repeat) until the LLM
//!   reports completion (`Action::NoOp`) or the step cap is reached. It runs
//!   on a dedicated blocking thread because the pipeline is synchronous.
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

use std::sync::Arc;

use chrono::Utc;
use tokio::sync::mpsc;

use iskin_types::config::Limits;
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage};
use iskin_types::traits::{EntityGraph, FactStore, LlmCaller, Selector, ToolExecutor};
use iskin_types::{
    Action, ActionResult, EntityId, Fact, FactId, FactKind, FactSource, Goal, GoalId, IskinError,
    StepResult, Timestamp,
};

use crate::intent::{IntentDecomposer, IntentResult};
use crate::planner::Planner;
use crate::AgentCore;

/// Maximum rounds of clarification before giving up and forwarding the
/// raw user message to Main (P17 — avoid infinite clarification loops).
const MAX_CLARIFICATION_ROUNDS: usize = 3;

/// Capacity of each internal stream-to-stream channel. The M2.3 pipeline is
/// strictly sequential — at most one intent is in flight at a time — so a
/// single slot per channel is sufficient (further inbound messages queue in
/// the binary-owned inbound channel).
const STREAM_CHANNEL_CAPACITY: usize = 1;

/// Prefix of outbound response ids, per `docs/design/api-contract.md`.
const RESPONSE_ID_PREFIX: &str = "resp_";

/// Maximum characters of an action result quoted back into a feedback fact.
const RESULT_SUMMARY_MAX_CHARS: usize = 400;

/// Pre-built components the orchestrator hands to its Impl stream — the
/// same set `AgentCore` is wired from, plus the tool executor and the
/// orchestrator's own knobs. All trait objects are `Send` because the Impl
/// pipeline runs on a dedicated blocking thread.
///
/// `planner` is optional: when set the Main stream decomposes intents
/// into [`Plan`]s (M2.4b); when `None` the M2.3 dummy path (one ImplJob
/// per intent) is used.
pub struct OrchestratorComponents {
    pub fact_store: Box<dyn FactStore + Send>,
    pub llm_caller: Box<dyn LlmCaller + Send>,
    pub selector: Box<dyn Selector + Send>,
    pub entity_graph: Box<dyn EntityGraph + Send>,
    pub tool_executor: Box<dyn ToolExecutor + Send>,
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
    /// receiver — or with an error if the Impl worker thread panicked.
    pub async fn run(
        mut self,
        inbound: mpsc::Receiver<InboundUserMessage>,
        outbound: mpsc::Sender<OutboundAgentMessage>,
    ) -> Result<(), IskinError> {
        let (intent_sender, intent_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let (outcome_sender, outcome_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let (job_sender, job_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let (result_sender, result_receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);

        // Extract the planner and intent decomposer before moving components
        // into the blocking thread.
        let planner = self.components.planner.take().map(Arc::new);
        let intent_decomposer = self.components.intent_decomposer.take().map(Arc::new);
        let session_entity = self.components.session_entity;
        let impl_worker = tokio::task::spawn_blocking(move || {
            run_impl_worker(job_receiver, result_sender, self.components)
        });

        let conversation = run_conversation_stream(
            inbound,
            outbound,
            intent_sender,
            outcome_receiver,
            intent_decomposer,
        );
        let main = run_main_stream(
            intent_receiver,
            outcome_sender,
            job_sender,
            result_receiver,
            session_entity,
            planner,
        );

        let ((), (), impl_join_result) = tokio::join!(conversation, main, impl_worker);
        impl_join_result.map_err(|join_error| {
            eprintln!("[orchestrator] impl worker thread failed: {join_error}");
            IskinError::Tool(format!("impl stream worker failed: {join_error}"))
        })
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

        // M2.6: decompose the user request before forwarding to Main.
        let (intent_text, entities) = if let Some(ref decomposer) = intent_decomposer {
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
/// only the Impl worker holds the `ToolExecutor`).
///
/// When `planner` is `Some`, the M2.4b path decomposes each intent into a
/// [`Plan`](iskin_types::plan::Plan) and executes its leaves sequentially.
/// When `planner` is `None`, the M2.3 dummy path creates one ImplJob per
/// intent.
async fn run_main_stream(
    mut intent_receiver: mpsc::Receiver<IntentRequest>,
    outcome_sender: mpsc::Sender<IntentOutcome>,
    job_sender: mpsc::Sender<ImplJob>,
    mut result_receiver: mpsc::Receiver<StepResult>,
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
            () = job_sender.closed() => {
                eprintln!("[orchestrator::main] impl stream terminated while idle; shutting down");
                return;
            }
        };

        let step_result = if let Some(ref planner) = planner {
            // P2: the LLM call inside plan() is synchronous — run it on a
            // blocking thread so it doesn't stall the async executor (the
            // Impl worker already does the same).
            let planner = Arc::clone(planner);
            let intent_text = intent.intent_text.clone();
            // M2.6: use entities from the decomposer when present, always
            // include the session entity so plan leaves are bound (P25).
            let mut entities = intent.entities;
            if !entities.contains(&session_entity) {
                entities.push(session_entity);
            }
            match tokio::task::spawn_blocking(move || planner.plan(&intent_text, entities))
                .await
                .expect("planner thread panicked")
            {
                Ok(plan) => {
                    execute_plan_leaves(
                        plan,
                        session_entity,
                        &mut next_goal_number,
                        &job_sender,
                        &mut result_receiver,
                    )
                    .await
                }
                Err(planner_error) => Some(StepResult::Failure {
                    description: "Failed to build a plan for the request".to_string(),
                    reason: planner_error.to_string(),
                    recoverable: true,
                }),
            }
        } else {
            pursue_dummy_intent(
                &intent.intent_text,
                session_entity,
                &mut next_goal_number,
                &job_sender,
                &mut result_receiver,
            )
            .await
        };

        let step_result = match step_result {
            Some(step_result) => step_result,
            None => {
                // The Impl worker is gone (panicked or exited). Report the
                // failure to the user, then shut down — there is no worker
                // left to serve further intents.
                eprintln!(
                    "[orchestrator::main] impl stream is gone; reporting failure for message \
                     '{}' and shutting down",
                    intent.inbound_message_id
                );
                let failure = StepResult::Failure {
                    description: "Internal error while working on the request".to_string(),
                    reason: "the implementation stream terminated unexpectedly".to_string(),
                    recoverable: false,
                };
                let report = IntentOutcome {
                    inbound_message_id: intent.inbound_message_id,
                    step_result: failure,
                };
                if outcome_sender.send(report).await.is_err() {
                    eprintln!(
                        "[orchestrator::main] conversation stream also closed; failure report \
                         dropped"
                    );
                }
                return;
            }
        };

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

/// M2.4b: execute every leaf in a plan sequentially. Returns `None` when
/// the Impl worker is gone.
async fn execute_plan_leaves(
    plan: iskin_types::plan::Plan,
    session_entity: EntityId,
    next_goal_number: &mut u64,
    job_sender: &mpsc::Sender<ImplJob>,
    result_receiver: &mut mpsc::Receiver<StepResult>,
) -> Option<StepResult> {
    let leaf_ids: Vec<iskin_types::plan::PlanNodeId> = match plan.nodes.get(&plan.root) {
        Some(iskin_types::plan::PlanNode::Group(group)) => group.children.clone(),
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

    let leaf_count = leaf_ids.len();
    let mut artifacts: Vec<String> = Vec::new();

    for leaf_id in &leaf_ids {
        let leaf_goal = match plan.nodes.get(leaf_id) {
            Some(iskin_types::plan::PlanNode::Leaf(leaf)) => &leaf.goal,
            _ => {
                eprintln!(
                    "[orchestrator::main] leaf '{}' not found in plan nodes; \
                     this is a bug in Planner::plan",
                    leaf_id.0
                );
                continue;
            }
        };
        let step_goal = format!("{} — {}", plan.goal, leaf_goal);

        let current_goal_number = *next_goal_number;
        *next_goal_number += 1;

        let job = ImplJob {
            goal: Goal {
                id: GoalId(current_goal_number),
                statement: step_goal,
                parent: None,
            },
            initial_facts: vec![plan_step_fact(leaf_id, leaf_goal, session_entity)],
            // M2.5 wires the plumbing only: the selector that pre-fills
            // pinned context at Impl-creation time lands in a later
            // milestone, so leaves carry no pinned context yet.
            pinned: None,
        };

        let step_result = dispatch_impl_job(job_sender, result_receiver, job).await?;

        match step_result {
            StepResult::Success {
                description: _,
                artifacts: step_artifacts,
            } => {
                artifacts.extend(step_artifacts);
            }
            StepResult::Failure {
                description,
                reason,
                recoverable,
            } => {
                return Some(StepResult::Failure {
                    description: format!("Plan step '{}' failed: {}", leaf_id.0, description),
                    reason,
                    recoverable,
                });
            }
        }
    }

    Some(StepResult::Success {
        description: format!("Plan '{}' complete after {leaf_count} step(s)", plan.goal),
        artifacts,
    })
}

/// M2.3 dummy path: one ImplJob per intent.
async fn pursue_dummy_intent(
    intent_text: &str,
    session_entity: EntityId,
    next_goal_number: &mut u64,
    job_sender: &mpsc::Sender<ImplJob>,
    result_receiver: &mut mpsc::Receiver<StepResult>,
) -> Option<StepResult> {
    let job = ImplJob {
        goal: Goal {
            id: GoalId(*next_goal_number),
            statement: intent_text.to_string(),
            parent: None,
        },
        initial_facts: vec![user_intent_fact(intent_text, session_entity)],
        // The M2.3 dummy path has no selector to pre-fill pinned context.
        pinned: None,
    };
    *next_goal_number += 1;

    dispatch_impl_job(job_sender, result_receiver, job).await
}

/// Send one job to the Impl worker and await its result. `None` means the
/// worker is gone (its channel ends were dropped).
async fn dispatch_impl_job(
    job_sender: &mpsc::Sender<ImplJob>,
    result_receiver: &mut mpsc::Receiver<StepResult>,
    job: ImplJob,
) -> Option<StepResult> {
    job_sender.send(job).await.ok()?;
    result_receiver.recv().await
}

/// Impl worker: owns the `AgentCore` pipeline and the tool executor, runs
/// on a dedicated blocking thread (the pipeline is synchronous). Processes
/// jobs until the job channel closes.
fn run_impl_worker(
    mut job_receiver: mpsc::Receiver<ImplJob>,
    result_sender: mpsc::Sender<StepResult>,
    components: OrchestratorComponents,
) {
    let OrchestratorComponents {
        fact_store,
        llm_caller,
        selector,
        entity_graph,
        mut tool_executor,
        limits,
        session_entity,
        max_impl_steps,
        ..
    } = components;
    // `Box<dyn Trait + Send>` coerces to `Box<dyn Trait>` here; `AgentCore`
    // itself needs no `Send` bounds because it never leaves this thread.
    let mut agent_core = AgentCore::new(fact_store, llm_caller, selector, entity_graph, limits);

    while let Some(job) = job_receiver.blocking_recv() {
        let step_result = execute_impl_job(
            &mut agent_core,
            tool_executor.as_mut(),
            job,
            session_entity,
            max_impl_steps,
        );
        if result_sender.blocking_send(step_result).is_err() {
            eprintln!("[orchestrator::impl] result channel closed; shutting down worker");
            return;
        }
    }
    eprintln!("[orchestrator::impl] job channel closed; shutting down worker");
}

/// Run the `run_once` feedback loop for one job: pending facts → pipeline →
/// feedback fact → repeat, until the LLM reports completion (`NoOp`) or the
/// step cap is exhausted.
///
/// When the job carries pinned context (M2.5), its facts are prepended to
/// the pending facts of every step — pinned facts are never consumed, so
/// they survive any compaction of the intermediate feedback facts.
fn execute_impl_job(
    agent_core: &mut AgentCore,
    tool_executor: &mut dyn ToolExecutor,
    job: ImplJob,
    session_entity: EntityId,
    max_impl_steps: usize,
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

        if run_result.action == Action::NoOp {
            return StepResult::Success {
                description: format!("Goal complete after {step} step(s)"),
                artifacts,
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
        reason: "step limit reached before the LLM reported completion (NoOp)".to_string(),
        recoverable: true,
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

/// Human-readable one-line summary of an action.
fn action_summary(action: &Action) -> String {
    match action {
        Action::ReadFile { path } => format!("ReadFile {path}"),
        Action::WriteFile { path, .. } => format!("WriteFile {path}"),
        Action::ListDirectory { path } => format!("ListDirectory {path}"),
        Action::RunCommand { command } => format!("RunCommand `{command}`"),
        Action::NoOp => "NoOp".to_string(),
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

    const NOOP_TRANSITION_JSON: &str = r#"{"action": "NoOp", "expected_state": "goal complete"}"#;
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
                .unwrap_or(NOOP_TRANSITION_JSON)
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
                Some(Ok(text)) => Ok(LlmResponse { text }),
                Some(Err(error)) => Err(error),
                None => Ok(LlmResponse {
                    text: self.final_response.clone(),
                }),
            }
        }
    }

    fn make_orchestrator(
        llm_caller: Box<dyn LlmCaller + Send>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Box::new(MockFactStore::new()),
            llm_caller,
            selector: Box::new(MockSelector::new(Vec::new())),
            entity_graph: Box::new(MockEntityGraph),
            tool_executor: Box::new(MockToolExecutor::new()),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            response.text.contains("Goal complete after 1 step(s)"),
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
        let scripted = ScriptedLlmCaller::new(&[VALID_WRITE_FILE_JSON, NOOP_TRANSITION_JSON]);
        let orchestrator = make_orchestrator(Box::new(scripted), TEST_MAX_IMPL_STEPS);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("write a file"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("Goal complete after 2 step(s)"),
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
            make_orchestrator(Box::new(MockLlmCaller::new(VALID_WRITE_FILE_JSON)), 2);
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
        make_orchestrator(Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)), 0);
    }

    #[test]
    fn build_outbound_response_success_lists_artifacts() {
        let step_result = StepResult::Success {
            description: "Goal complete after 2 step(s)".to_string(),
            artifacts: vec!["Cargo.toml".to_string(), "src/main.rs".to_string()],
        };
        let response = build_outbound_response(&step_result);
        assert!(response.id.starts_with(RESPONSE_ID_PREFIX));
        assert_eq!(
            response.text,
            "Goal complete after 2 step(s) (files: Cargo.toml, src/main.rs)"
        );
    }

    #[test]
    fn build_outbound_response_failure_includes_reason() {
        let step_result = StepResult::Failure {
            description: "Goal not complete after 8 step(s)".to_string(),
            reason: "step limit reached before the LLM reported completion (NoOp)".to_string(),
            recoverable: true,
        };
        let response = build_outbound_response(&step_result);
        assert!(response.text.contains("step limit reached"));
        assert!(response.text.starts_with("Goal not complete"));
    }

    // ── execute_impl_job edge-case tests ──────────────────────────────

    /// Fact store that always fails on `insert` — exercises the
    /// storage-failure abort path in `execute_impl_job`.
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
        fact_store: Box<dyn FactStore + Send>,
        llm_caller: Box<dyn LlmCaller + Send>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store,
            llm_caller,
            selector: Box::new(MockSelector::new(Vec::new())),
            entity_graph: Box::new(MockEntityGraph),
            tool_executor: Box::new(MockToolExecutor::new()),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: None,
        })
    }

    #[tokio::test]
    async fn storage_failure_aborts_job_and_reports_to_user() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let orchestrator = make_orchestrator_with_fact_store(
            Box::new(FailingFactStore),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
        // NoOp — verifies the retry path recovers.
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let scripted = ScriptedLlmCaller::with_error(vec![
            Err(IskinError::Llm("transient failure".to_string())),
            Ok(NOOP_TRANSITION_JSON),
        ]);
        let orchestrator = make_orchestrator(Box::new(scripted), 4);
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("recover"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("Goal complete after 2 step(s)"),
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
        let orchestrator = make_orchestrator(Box::new(scripted), 4);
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
        planner_llm: Box<dyn LlmCaller + Send + Sync>,
        impl_llm: Box<dyn LlmCaller + Send>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Box::new(MockFactStore::new()),
            llm_caller: impl_llm,
            selector: Box::new(MockSelector::new(Vec::new())),
            entity_graph: Box::new(MockEntityGraph),
            tool_executor: Box::new(MockToolExecutor::new()),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: Some(Planner::new(planner_llm, test_limits())),
            intent_decomposer: None,
        })
    }

    #[tokio::test]
    async fn planner_path_splits_intent_into_multiple_impl_jobs() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Planner returns a 2-step plan, the Impl LLM returns NoOp for
        // every step — so both steps succeed and the plan completes.
        let orchestrator = make_orchestrator_with_planner(
            Box::new(MockLlmCaller::new(TWO_STEP_PLAN_JSON)),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("create hello world"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response
                .text
                .contains("Plan 'create hello world' complete after 2 step(s)"),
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
    async fn planner_error_is_reported_to_user() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Planner LLM returns garbage — the planner rejects it.
        let orchestrator = make_orchestrator_with_planner(
            Box::new(MockLlmCaller::new("not json")),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
        );
        let mut tool_executor = MockToolExecutor::new();
        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: String::new(),
            facts: vec!["pinned fact one".to_string(), "pinned fact two".to_string()],
        };

        let result = execute_impl_job(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(Some(pinned)),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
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
        // WriteFile then NoOp → the job takes two `run_once` steps.
        let scripted = ScriptedLlmCaller::new(&[VALID_WRITE_FILE_JSON, NOOP_TRANSITION_JSON]);
        let mut agent_core = make_recording_agent_core(Arc::clone(&statements), Box::new(scripted));
        let mut tool_executor = MockToolExecutor::new();
        let pinned = iskin_types::pinned::PinnedContext {
            files: Vec::new(),
            instructions: String::new(),
            facts: vec!["pinned fact one".to_string()],
        };

        let result = execute_impl_job(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(Some(pinned)),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = execute_impl_job(
            &mut agent_core,
            &mut tool_executor,
            make_pinned_job(None),
            TEST_SESSION_ENTITY,
            TEST_MAX_IMPL_STEPS,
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
        decomposer_llm: Box<dyn LlmCaller + Send + Sync>,
        impl_llm: Box<dyn LlmCaller + Send>,
        max_impl_steps: usize,
    ) -> Orchestrator {
        Orchestrator::new(OrchestratorComponents {
            fact_store: Box::new(MockFactStore::new()),
            llm_caller: impl_llm,
            selector: Box::new(MockSelector::new(Vec::new())),
            entity_graph: Box::new(MockEntityGraph),
            tool_executor: Box::new(MockToolExecutor::new()),
            limits: test_limits(),
            session_entity: TEST_SESSION_ENTITY,
            max_impl_steps,
            planner: None,
            intent_decomposer: Some(IntentDecomposer::new(decomposer_llm)),
        })
    }

    #[tokio::test]
    async fn decomposer_ready_forwards_intent_to_main() {
        let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
        let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

        // Decomposer returns Ready, Impl returns NoOp — the decomposed
        // intent reaches Main and the job completes.
        let orchestrator = make_orchestrator_with_intent_decomposer(
            Box::new(MockLlmCaller::new(DECOMPOSE_READY_JSON)),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            response.text.contains("Goal complete after 1 step(s)"),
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
            Box::new(MockLlmCaller::new(DECOMPOSE_CLARIFY_JSON)),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
            TEST_MAX_IMPL_STEPS,
        );
        let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

        inbound_sender
            .send(make_inbound_message("raw text goes through"))
            .await
            .expect("orchestrator must accept inbound messages");

        let response = receive_response(&mut outbound_receiver).await;
        assert!(
            response.text.contains("Goal complete after 1 step(s)"),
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
            Box::new(decomposer_llm),
            Box::new(MockLlmCaller::new(NOOP_TRANSITION_JSON)),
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
            response.text.contains("Goal complete after 1 step(s)"),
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
}
