//! M2 integration tests — end-to-end orchestrator pipeline with mock LLMs.
//!
//! All tests are type 2 (TR1): no real LLM calls, no tokens consumed.
//! Mock LLM callers return scripted JSON responses through trait objects.
//!
//! Covered paths:
//! - Test 1: happy path — user message → decomposer ready → planner 2-step
//!   plan → Impl workers complete → success
//! - Test 2: clarification path — decomposer returns clarify → question
//!   delivered to user, planner never called
//! - Test 3: plan failure — planner returns plan with too many steps
//!   (> max_group_children) → failure reported to user
//! - Test 4: impl escalation — Impl worker produces an action that the tool
//!   executor blocks → escalation question delivered to user

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use tokio::sync::mpsc;

use iskin_core::intent::IntentDecomposer;
use iskin_core::orchestrator::{Orchestrator, OrchestratorComponents};
use iskin_core::planner::Planner;
use iskin_types::config::Limits;
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage};
use iskin_types::traits::{
    EntityGraph, FactStore, LlmCaller, LlmRequest, LlmResponse, Selector, ToolExecutor,
};
use iskin_types::{Action, ActionResult, EntityId, Fact, FactId, Goal, IskinError, RankedFacts};

// ── Constants ────────────────────────────────────────────────────────────

const RESPONSE_ID_PREFIX: &str = "resp_";
const TEST_SESSION_ENTITY: EntityId = EntityId(1);
const TEST_MAX_IMPL_STEPS: usize = 4;
const TEST_CHANNEL_CAPACITY: usize = 8;
const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

// ── Mock LLM callers ─────────────────────────────────────────────────────

/// LLM caller that always returns a fixed response.
struct FixedLlmCaller {
    response: String,
}

impl FixedLlmCaller {
    fn new(response: &str) -> Self {
        Self {
            response: response.to_string(),
        }
    }
}

impl LlmCaller for FixedLlmCaller {
    fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Ok(LlmResponse {
            text: self.response.clone(),
        })
    }
}

/// LLM caller that always returns an error.
struct ErrorLlmCaller;

impl LlmCaller for ErrorLlmCaller {
    fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Err(IskinError::Llm("mock LLM failure".to_string()))
    }
}

/// LLM caller that increments a shared counter on every call, then returns
/// a scripted response. Used to verify whether a particular component's
/// LLM was invoked.
struct CountingLlmCaller {
    counter: Arc<Mutex<usize>>,
    response: String,
}

impl CountingLlmCaller {
    fn new(counter: Arc<Mutex<usize>>, response: &str) -> Self {
        Self {
            counter,
            response: response.to_string(),
        }
    }
}

impl LlmCaller for CountingLlmCaller {
    fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        *self.counter.lock().expect("counting LLM mutex poisoned") += 1;
        Ok(LlmResponse {
            text: self.response.clone(),
        })
    }
}

// ── Mock fact store ───────────────────────────────────────────────────────

struct MockFactStore {
    facts: HashMap<FactId, Fact>,
    next_id: u64,
}

impl MockFactStore {
    fn new() -> Self {
        Self {
            facts: HashMap::new(),
            next_id: 1,
        }
    }
}

impl FactStore for MockFactStore {
    fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
        let id = FactId(self.next_id);
        self.next_id += 1;
        let mut fact_with_id = fact;
        fact_with_id.id = id;
        self.facts.insert(id, fact_with_id);
        Ok(id)
    }

    fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
        Ok(self.facts.get(&id).cloned())
    }

    fn all(&self) -> Result<Vec<Fact>, IskinError> {
        Ok(self.facts.values().cloned().collect())
    }

    fn touch(&mut self, _id: FactId) -> Result<(), IskinError> {
        Ok(())
    }
}

// ── Mock selector ─────────────────────────────────────────────────────────

/// Selector that returns no facts — all four ranked lists empty.
struct EmptySelector;

impl Selector for EmptySelector {
    fn select(
        &self,
        _goal: &Goal,
        _fact_store: &mut dyn FactStore,
        _entity_graph: &dyn EntityGraph,
    ) -> Result<RankedFacts, IskinError> {
        Ok(RankedFacts::default())
    }
}

// ── Mock entity graph ─────────────────────────────────────────────────────

struct EmptyEntityGraph;

impl EntityGraph for EmptyEntityGraph {
    fn related(&self, _id: EntityId, _relation: &str) -> Result<Vec<EntityId>, IskinError> {
        Ok(Vec::new())
    }

    fn neighbors(&self, _id: EntityId) -> Result<Vec<EntityId>, IskinError> {
        Ok(Vec::new())
    }
}

// ── Mock tool executor ────────────────────────────────────────────────────

/// Tool executor that always returns NoOp — all actions succeed silently.
struct NoOpToolExecutor;

impl ToolExecutor for NoOpToolExecutor {
    fn execute(&mut self, _action: &Action) -> Result<ActionResult, IskinError> {
        Ok(ActionResult::NoOp)
    }
}

/// Tool executor that returns ConfirmationRequired for RunCommand, NoOp
/// for everything else. Used to test the escalation path.
struct EscalatingToolExecutor;

impl ToolExecutor for EscalatingToolExecutor {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
        match action {
            Action::RunCommand { .. } => Ok(ActionResult::ConfirmationRequired {
                action: action.clone(),
                reason: "shell command requires confirmation".to_string(),
            }),
            _ => Ok(ActionResult::NoOp),
        }
    }
}

// ── Shared helpers ────────────────────────────────────────────────────────

/// Build a default `Limits` instance for tests, identical to what the
/// orchestrator's own tests use (via `Limits::test_default()`).
fn test_limits() -> Arc<Limits> {
    Arc::new(Limits::test_default())
}

/// Build an `InboundUserMessage` with a generated unique id.
fn make_inbound_message(text: &str) -> InboundUserMessage {
    InboundUserMessage {
        id: format!("msg_{}", uuid::Uuid::new_v4()),
        text: text.to_string(),
        timestamp: Utc::now(),
    }
}

/// Receive one outbound response, asserting it arrives within the test
/// timeout and the channel is not closed early.
async fn receive_response(
    outbound_receiver: &mut mpsc::Receiver<OutboundAgentMessage>,
) -> OutboundAgentMessage {
    tokio::time::timeout(TEST_TIMEOUT, outbound_receiver.recv())
        .await
        .expect("timed out waiting for an outbound response")
        .expect("outbound channel closed before a response arrived")
}

// ── Orchestrator constructor helpers ──────────────────────────────────────

/// Build an OrchestratorComponents with separate LLM callers for the
/// three roles: decomposer, planner, and impl worker.
fn make_components(
    decomposer_llm: Arc<dyn LlmCaller + Send + Sync>,
    planner_llm: Arc<dyn LlmCaller + Send + Sync>,
    impl_llm: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor: Box<dyn ToolExecutor + Send>,
) -> OrchestratorComponents {
    OrchestratorComponents {
        fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
        llm_caller: impl_llm,
        selector: Arc::new(EmptySelector),
        entity_graph: Arc::new(EmptyEntityGraph),
        tool_executor: Arc::new(Mutex::new(tool_executor)),
        limits: test_limits(),
        session_entity: TEST_SESSION_ENTITY,
        max_impl_steps: TEST_MAX_IMPL_STEPS,
        planner: Some(Planner::new(planner_llm, test_limits())),
        intent_decomposer: Some(IntentDecomposer::new(decomposer_llm)),
    }
}

// ── Decomposer-ready + planner-ready ──────────────────────────────────────

/// Decomposer JSON: the request is clear — produce a concrete intent.
const DECOMPOSE_READY_JSON: &str =
    r#"{"status": "ready", "intent": "Add unit tests for iskin_core"}"#;

/// Planner JSON: a simple 2-step linear plan.
const TWO_STEP_PLAN_JSON: &str = r#"{"goal": "Add unit tests for iskin_core", "steps": [
    {"id": "s1", "description": "Create test file at crates/iskin_core/tests/integration.rs"},
    {"id": "s2", "description": "Run cargo test to verify all tests pass"}
]}"#;

/// Impl LLM response: the task is done — NoOp.
const IMPL_NOOP_JSON: &str = r#"{"action": "NoOp", "expected_state": "goal complete"}"#;

/// Impl LLM response: RunCommand that the EscalatingToolExecutor will block.
const IMPL_RUN_COMMAND_JSON: &str = r#"{"action": {"RunCommand": {"command": "rm -rf /tmp/cache"}}, "expected_state": "cache cleared"}"#;

// ══════════════════════════════════════════════════════════════════════════
// Test 1: Happy Path — user message → complete plan → success
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn happy_path_user_message_completes_plan_successfully() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    let components = make_components(
        Arc::new(FixedLlmCaller::new(DECOMPOSE_READY_JSON)),
        Arc::new(FixedLlmCaller::new(TWO_STEP_PLAN_JSON)),
        Arc::new(FixedLlmCaller::new(IMPL_NOOP_JSON)),
        Box::new(NoOpToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Add unit tests for iskin_core"))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;

    // The response id must follow the resp_<uuid> contract.
    assert!(
        response.id.starts_with(RESPONSE_ID_PREFIX),
        "response id must start with 'resp_', got: {}",
        response.id
    );
    // Text must NOT be empty.
    assert!(!response.text.is_empty(), "response text must not be empty");
    // The plan completed successfully — text must mention completion.
    assert!(
        response.text.contains("succeeded") || response.text.contains("completed"),
        "happy path response must indicate plan completion, got: {}",
        response.text
    );
    // Text must NOT contain failure or escalation markers.
    assert!(
        !response.text.contains("failed") && !response.text.contains("Escalated"),
        "happy path must not contain failure/escalation, got: {}",
        response.text
    );

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");
}

// ══════════════════════════════════════════════════════════════════════════
// Test 2: Clarification Path — ambiguous user message
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn ambiguous_message_triggers_clarification_sans_planner_call() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // The planner LLM must NOT be called when the decomposer returns
    // Clarify. We track this with a shared counter.
    let planner_call_count = Arc::new(Mutex::new(0usize));
    let counting_planner = Arc::new(CountingLlmCaller::new(
        Arc::clone(&planner_call_count),
        TWO_STEP_PLAN_JSON,
    ));

    let components = make_components(
        Arc::new(FixedLlmCaller::new(
            r#"{"status": "clarify", "question": "Which crate should I test?"}"#,
        )),
        counting_planner,
        Arc::new(ErrorLlmCaller), // impl LLM — must never be reached
        Box::new(NoOpToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Add tests"))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;

    // The response must contain the clarification question.
    assert!(
        response.text.contains("Which crate should I test?"),
        "clarification response must contain the question, got: {}",
        response.text
    );
    // The response id must follow the contract.
    assert!(
        response.id.starts_with(RESPONSE_ID_PREFIX),
        "clarification response must start with 'resp_', got: {}",
        response.id
    );

    // Shut down and verify the planner was never called.
    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");

    let count = *planner_call_count.lock().expect("counting mutex poisoned");
    assert_eq!(
        count, 0,
        "planner must not be called when the decomposer returns Clarify"
    );
}

// ══════════════════════════════════════════════════════════════════════════
// Test 3: Plan Failure — planner returns plan with too many steps
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn plan_with_too_many_steps_is_rejected_with_failure() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // Plan with 15 steps — exceeds the default max_group_children limit of 10.
    let too_many_steps_plan = build_large_plan_json(15);

    let components = make_components(
        Arc::new(FixedLlmCaller::new(DECOMPOSE_READY_JSON)),
        Arc::new(FixedLlmCaller::new(&too_many_steps_plan)),
        Arc::new(ErrorLlmCaller), // impl LLM — must never be reached
        Box::new(NoOpToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message(
            "Add comprehensive tests for everything",
        ))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;

    // Must contain a failure indication.
    assert!(
        response.text.contains("Failed to build a plan")
            || response.text.contains("exceeding the limit"),
        "oversized plan must produce a failure message, got: {}",
        response.text
    );
    // Must NOT be a success message.
    assert!(
        !response.text.contains("succeeded") && !response.text.contains("completed"),
        "oversized plan must not be reported as success, got: {}",
        response.text
    );

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");
}

/// Build a planner response JSON with `count` steps, each with a unique id
/// and description.
fn build_large_plan_json(count: usize) -> String {
    let steps: Vec<String> = (1..=count)
        .map(|n| format!(r#"{{"id": "s{n}", "description": "Step {n} — do something"}}"#))
        .collect();
    format!(
        r#"{{"goal": "Comprehensive test suite", "steps": [{}]}}"#,
        steps.join(", ")
    )
}

// ══════════════════════════════════════════════════════════════════════════
// Test 4: Impl Escalation — Impl needs user confirmation
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn impl_blocked_action_is_escalated_to_user() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // Single-step plan — the one leaf will escalate.
    let single_step_plan = r#"{"goal": "Clean up temporary files", "steps": [
        {"id": "s1", "description": "Remove old build artifacts"}
    ]}"#;

    let components = make_components(
        Arc::new(FixedLlmCaller::new(
            r#"{"status": "ready", "intent": "Clean up temporary files"}"#,
        )),
        Arc::new(FixedLlmCaller::new(single_step_plan)),
        Arc::new(FixedLlmCaller::new(IMPL_RUN_COMMAND_JSON)),
        Box::new(EscalatingToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Clean up temporary files"))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;

    // Must contain escalation/confirmation content.
    assert!(
        response.text.contains("Question:")
            || response.text.contains("confirmation")
            || response.text.contains("Needs your input")
            || response.text.contains("needs your input"),
        "escalated action must produce a confirmation/Question message, got: {}",
        response.text
    );
    // Must NOT be a success message.
    assert!(
        !response.text.contains("succeeded") && !response.text.contains("completed"),
        "escalation must not be reported as success, got: {}",
        response.text
    );
    // The response id must follow the contract.
    assert!(
        response.id.starts_with(RESPONSE_ID_PREFIX),
        "response id must start with 'resp_', got: {}",
        response.id
    );

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");
}
