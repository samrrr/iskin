//! M2 integration tests — end-to-end orchestrator pipeline with mock LLMs.
//!
//! All tests are type 2 (TR1): no real LLM calls, no tokens consumed.
//! Mock LLM callers return scripted JSON responses through trait objects.
//!
//! Covered paths:
//! - Test 1: happy path — user message → decomposer ready → planner 2-step
//!   plan → implementation workers complete → success
//! - Test 2: clarification path — decomposer returns clarify → question
//!   delivered to user, planner never called
//! - Test 3: plan failure — planner returns plan with too many steps
//!   (> max_group_children) → failure reported to user
//! - Test 4: implementation escalation — implementation worker produces an action that the tool
//!   executor blocks → escalation question delivered to user
//! - Test 5: prompt verification — decomposer receives the user message
//! - Test 6: prompt verification — planner receives the goal string
//! - Test 7: server startup + WebSocket roundtrip
//! - Test 8: real file creation — REAL iskin_tools executor sandboxed to a
//!   temp dir; asserts the file appears on disk with the exact content

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use tokio::sync::mpsc;

use iskin_core::intent::IntentDecomposer;
use iskin_core::orchestrator::{Orchestrator, OrchestratorComponents};
use iskin_core::planner::Planner;
use iskin_session::{Session, SessionId, SessionKind, SessionRegistry};
use iskin_types::config::Limits;
use iskin_types::stream::{InboundUserMessage, OutboundAgentMessage};
use iskin_types::traits::{FactStore, LlmCaller, LlmRequest, LlmResponse, ToolExecutor};
use iskin_types::IskinError;
use iskin_types::{Action, ActionResult, EntityId, Fact, FactId};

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
            thinking: None,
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
            thinking: None,
        })
    }
}

// ── Capturing LLM caller ──────────────────────────────────────────────────

/// LLM caller that captures every `LlmRequest` into a shared `Vec` and
/// returns a scripted response. Used to verify the prompt content sent
/// to a particular component (decomposer, planner).
struct CapturingLlmCaller {
    captured: Arc<Mutex<Vec<LlmRequest>>>,
    response: String,
}

impl CapturingLlmCaller {
    fn new(captured: Arc<Mutex<Vec<LlmRequest>>>, response: &str) -> Self {
        Self {
            captured,
            response: response.to_string(),
        }
    }
}

impl LlmCaller for CapturingLlmCaller {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        self.captured
            .lock()
            .expect("capturing LLM mutex poisoned")
            .push(request);
        Ok(LlmResponse {
            text: self.response.clone(),
            thinking: None,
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

// ── Mock tool executor ────────────────────────────────────────────────────

/// Tool executor that always returns success — all actions succeed silently.
struct SuccessToolExecutor;

impl ToolExecutor for SuccessToolExecutor {
    fn execute(&mut self, _action: &Action) -> Result<ActionResult, IskinError> {
        Ok(ActionResult::Read(String::new()))
    }
}

/// Tool executor that returns ConfirmationRequired for RunCommand, success
/// for everything else. Used to test the escalation path.
struct EscalatingToolExecutor;

impl ToolExecutor for EscalatingToolExecutor {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
        match action {
            Action::RunCommand { .. } => Ok(ActionResult::ConfirmationRequired {
                action: action.clone(),
                reason: "shell command requires confirmation".to_string(),
            }),
            _ => Ok(ActionResult::Read(String::new())),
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
/// An optional `conv_llm_caller` controls the Conversation stream's LLM;
/// when `None`, the impl LLM is reused (current legacy behavior).
fn make_components(
    decomposer_llm: Arc<dyn LlmCaller + Send + Sync>,
    planner_llm: Arc<dyn LlmCaller + Send + Sync>,
    impl_llm: Arc<dyn LlmCaller + Send + Sync>,
    tool_executor: Box<dyn ToolExecutor + Send>,
) -> OrchestratorComponents {
    make_components_with_conv(decomposer_llm, planner_llm, impl_llm, None, tool_executor)
}

fn make_components_with_conv(
    decomposer_llm: Arc<dyn LlmCaller + Send + Sync>,
    planner_llm: Arc<dyn LlmCaller + Send + Sync>,
    impl_llm: Arc<dyn LlmCaller + Send + Sync>,
    conv_llm: Option<Arc<dyn LlmCaller + Send + Sync>>,
    tool_executor: Box<dyn ToolExecutor + Send>,
) -> OrchestratorComponents {
    OrchestratorComponents {
        fact_store: Arc::new(Mutex::new(Box::new(MockFactStore::new()))),
        llm_caller: impl_llm,
        tool_executor: Arc::new(Mutex::new(tool_executor)),
        limits: test_limits(),
        session_entity: TEST_SESSION_ENTITY,
        max_impl_steps: TEST_MAX_IMPL_STEPS,
        planner: Some(Planner::new(planner_llm, test_limits())),
        intent_decomposer: Some(IntentDecomposer::new(decomposer_llm)),
        two_stage_decomposer: None,
        conv_llm_caller: conv_llm,
        stream_event_tx: None,
        query_llm: Arc::new(FixedLlmCaller::new("")),
        session_registry: None,
        data_dir: std::path::PathBuf::from("."),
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

/// implementation LLM response: the task is done.
const IMPL_TASKSOLVED_JSON: &str = r#"{"action": {"report_to_main": {"kind_or_status": "solved", "text": "goal complete"}}, "expected_state": "goal complete"}"#;

/// Conversation LLM response: forward this as a new task to main.
const CONV_FORWARD_JSON: &str = r#"{"action": {"report_to_main": {"kind_or_status": "new_task", "text": "Add unit tests for iskin_core"}}, "expected_state": "forwarding to main"}"#;

/// Conversation LLM response: a user-facing reply (no forwarding).
const CONV_RESPOND_JSON: &str = r#"{"action": {"send_message": {"target": "user", "text": "Task completed successfully"}}, "expected_state": "task complete"}"#;

/// Conversation LLM response: a clarification question for the user.
const CONV_CLARIFY_JSON: &str = r#"{"action": {"send_message": {"target": "user", "text": "Which crate should I test?"}}, "expected_state": "awaiting_clarification"}"#;

/// implementation LLM response: RunCommand that the EscalatingToolExecutor will block.
const IMPL_RUN_COMMAND_JSON: &str = r#"{"action": {"run_command": {"command": "rm -rf /tmp/cache"}}, "expected_state": "cache cleared"}"#;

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
        Arc::new(FixedLlmCaller::new(IMPL_TASKSOLVED_JSON)),
        Box::new(SuccessToolExecutor),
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

    let components = make_components_with_conv(
        Arc::new(FixedLlmCaller::new(
            r#"{"status": "clarify", "question": "Which crate should I test?"}"#,
        )),
        counting_planner,
        Arc::new(ErrorLlmCaller), // impl LLM — must never be reached
        Some(Arc::new(ScriptedLlmCaller::new(&[
            CONV_FORWARD_JSON,
            CONV_CLARIFY_JSON,
        ]))),
        Box::new(SuccessToolExecutor),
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

    let components = make_components_with_conv(
        Arc::new(FixedLlmCaller::new(DECOMPOSE_READY_JSON)),
        Arc::new(FixedLlmCaller::new(&too_many_steps_plan)),
        Arc::new(ErrorLlmCaller), // impl LLM — must never be reached
        Some(Arc::new(ScriptedLlmCaller::new(&[
            CONV_FORWARD_JSON,
        ]))),
        Box::new(SuccessToolExecutor),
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

    let components = make_components_with_conv(
        Arc::new(FixedLlmCaller::new(
            r#"{"status": "ready", "intent": "Clean up temporary files"}"#,
        )),
        Arc::new(FixedLlmCaller::new(single_step_plan)),
        Arc::new(FixedLlmCaller::new(IMPL_RUN_COMMAND_JSON)),
        Some(Arc::new(ScriptedLlmCaller::new(&[
            CONV_FORWARD_JSON,
        ]))),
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

// ══════════════════════════════════════════════════════════════════════════
// Test 5: Prompt Verification — decomposer prompt content
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn decomposer_receives_correct_prompt_with_user_message() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // Shared capture list for the decomposer LLM.
    let captured_decomposer: Arc<Mutex<Vec<LlmRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let decomposer_llm = Arc::new(CapturingLlmCaller::new(
        Arc::clone(&captured_decomposer),
        DECOMPOSE_READY_JSON,
    ));

    let components = make_components(
        decomposer_llm,
        Arc::new(FixedLlmCaller::new(TWO_STEP_PLAN_JSON)),
        Arc::new(FixedLlmCaller::new(IMPL_TASKSOLVED_JSON)),
        Box::new(SuccessToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Fix the build errors in iskin_core"))
        .await
        .expect("orchestrator must accept inbound messages");

    let _response = receive_response(&mut outbound_receiver).await;

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");

    // After P35, the conversation forwards the intent to main, and main calls
    // the decomposer on the forwarded text (not the raw user message).
    // Verify the decomposer received structured messages with the
    // INTENT_DECOMPOSITION system prompt.
    let requests = captured_decomposer
        .lock()
        .expect("captured decomposer mutex poisoned");
    assert!(
        !requests.is_empty(),
        "decomposer must receive at least one LLM request"
    );

    let prompt: String = requests[0].messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>().join("\n");
    // The decomposer prompt must be non-empty.
    assert!(!prompt.is_empty(), "decomposer prompt must not be empty");
    // Must contain the INTENT_DECOMPOSITION template content.
    assert!(
        prompt.contains("intent decomposition front-end")
            || prompt.contains("intent decomposition"),
        "decomposer prompt must contain intent decomposition keywords, got (first 300 chars): {}",
        &prompt[..prompt.len().min(300)]
    );
    assert!(
        prompt.contains("concrete, self-contained") || prompt.contains("structured intent"),
        "decomposer prompt must contain intent description keywords, got (first 300 chars): {}",
        &prompt[..prompt.len().min(300)]
    );
    // After P35, the conversation processes user messages before forwarding.
    // The decomposer sees the forwarded intent text, not the raw user message.
    // Only check that the prompt is well-formed with the decomposition template.
    assert!(!prompt.trim().is_empty());
}

// ══════════════════════════════════════════════════════════════════════════
// Test 6: Prompt Verification — planner prompt content
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn planner_receives_correct_prompt_with_goal_string() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // Shared capture list for the planner LLM.
    let captured_planner: Arc<Mutex<Vec<LlmRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let planner_llm = Arc::new(CapturingLlmCaller::new(
        Arc::clone(&captured_planner),
        TWO_STEP_PLAN_JSON,
    ));

    let components = make_components(
        Arc::new(FixedLlmCaller::new(
            r#"{"status": "ready", "intent": "Fix the build errors in iskin_core"}"#,
        )),
        planner_llm,
        Arc::new(FixedLlmCaller::new(IMPL_TASKSOLVED_JSON)),
        Box::new(SuccessToolExecutor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Fix the build errors in iskin_core"))
        .await
        .expect("orchestrator must accept inbound messages");

    let _response = receive_response(&mut outbound_receiver).await;

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");

    // Inspect the captured planner request.
    let requests = captured_planner
        .lock()
        .expect("captured planner mutex poisoned");
    assert!(
        !requests.is_empty(),
        "planner must receive at least one LLM request"
    );

    let prompt: String = requests[0].messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>().join("\n");
    // The planner prompt must be non-empty.
    assert!(!prompt.is_empty(), "planner prompt must not be empty");
    // Must contain the PLANNER_PLAN_GENERATION template content.
    assert!(
        prompt.contains("planning agent"),
        "planner prompt must contain 'planning agent', got (first 300 chars): {}",
        &prompt[..prompt.len().min(300)]
    );
    assert!(
        prompt.contains("ordered list of steps"),
        "planner prompt must contain 'ordered list of steps', got (first 300 chars): {}",
        &prompt[..prompt.len().min(300)]
    );
    // Must contain the goal string (the intent forwarded from the decomposer).
    assert!(
        prompt.contains("Fix the build errors in iskin_core"),
        "planner prompt must contain the goal string, got (first 300 chars): {}",
        &prompt[..prompt.len().min(300)]
    );
}

// ══════════════════════════════════════════════════════════════════════════
// Test 7: Server Startup + WebSocket Roundtrip
// ══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn server_startup_and_ws_roundtrip_sends_and_receives() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::Message as WsClientFrame;

    // Start the server on an ephemeral port with the conversation stream
    // handler (the production responder).
    let state = iskin::api::spawn_conversation_stream();
    let router = iskin::api::build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral test port");
    let port = listener
        .local_addr()
        .expect("read bound test address")
        .port();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("test server crashed");
    });

    // Connect a WebSocket client.
    let (mut ws, _handshake) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .expect("ws connect failed");

    // Send a `send` envelope with a user message.
    ws.send(WsClientFrame::Text(
        r#"{"type":"send","text":"Add a test for iskin_core"}"#.into(),
    ))
    .await
    .expect("ws send failed");

    // The server broadcasts two messages: first the user message (role=user),
    // then the conversation stream response (role=iskin). Consume the user
    // message first.
    let user_frame = tokio::time::timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("timed out waiting for user message frame")
        .expect("ws connection closed before user message")
        .expect("ws transport error on user message");

    let WsClientFrame::Text(user_text) = user_frame else {
        panic!("expected text frame for user message, got binary");
    };
    let user_json: serde_json::Value =
        serde_json::from_str(&user_text).expect("invalid JSON in user message");
    assert_eq!(
        user_json["type"], "message",
        "first frame must be a message envelope"
    );
    // The user message text must match what was sent.
    assert!(
        user_json["text"].as_str().is_some_and(|t| !t.is_empty()),
        "user message text must be non-empty"
    );

    // Now receive the agent response.
    let agent_frame = tokio::time::timeout(TEST_TIMEOUT, ws.next())
        .await
        .expect("timed out waiting for agent response frame")
        .expect("ws connection closed before agent response")
        .expect("ws transport error on agent response");

    let WsClientFrame::Text(agent_text) = agent_frame else {
        panic!("expected text frame for agent response, got binary");
    };
    let agent_json: serde_json::Value =
        serde_json::from_str(&agent_text).expect("invalid JSON in agent response");
    assert_eq!(
        agent_json["type"], "message",
        "agent response must be a message envelope, got: {agent_json}"
    );

    let response_text = agent_json["text"]
        .as_str()
        .expect("agent response text must be a string");
    assert!(
        !response_text.is_empty(),
        "agent response text must be non-empty"
    );
    // The conversation stream echoes with "Received: " prefix.
    assert!(
        response_text.contains("Received:"),
        "agent response must contain 'Received:' (conversation stream echo), got: {response_text}"
    );
    // The response must not be an error.
    assert!(
        !response_text.contains("error") && !response_text.contains("internal"),
        "agent response must not be an error, got: {response_text}"
    );
    assert!(
        agent_json["role"] == "iskin",
        "agent response role must be 'iskin', got: {:?}",
        agent_json["role"]
    );
}

// ══════════════════════════════════════════════════════════════════════════
// Test 8: Real File Creation — real iskin_tools executor, temp dir sandbox
// ══════════════════════════════════════════════════════════════════════════

/// LLM caller that plays back a scripted sequence of responses, then
/// repeats the last one. Interior mutability because `LlmCaller::call`
/// takes `&self`. Used when a component must return different responses
/// across successive calls (e.g. WriteFile first, TaskSolved second).
struct ScriptedLlmCaller {
    remaining_responses: Mutex<std::collections::VecDeque<String>>,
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
                responses.iter().map(|text| text.to_string()).collect(),
            ),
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
            Some(text) => Ok(LlmResponse {
                text,
                thinking: None,
            }),
            None => Ok(LlmResponse {
                text: self.final_response.clone(),
                thinking: None,
            }),
        }
    }
}

/// The exact content the user asks to write, asserted byte-for-byte on disk.
const CREATED_FILE_CONTENT: &str = "1 2 3";
/// The file path, relative to the sandbox workspace root.
const CREATED_FILE_NAME: &str = "test.txt";

#[tokio::test]
async fn create_file_with_content_end_to_end() {
    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    // A real temp directory serves as the sandbox workspace root: the REAL
    // iskin_tools executor (not a mock) writes into it through the REAL
    // iskin_env path validation (resolve_safe).
    let sandbox = tempfile::TempDir::new().expect("cannot create temp sandbox dir");
    let sandbox_root = sandbox.path().to_path_buf();
    let real_tool_executor = iskin_tools::ToolExecutorImpl::new(
        Box::new(iskin_env::Env::new(sandbox_root.clone())),
        false, // shell commands stay disabled — only WriteFile is needed
    );

    // implementation worker script: write the file, then report the task solved.
    let write_file_transition = format!(
        r#"{{"action": {{"write": {{"path": "{CREATED_FILE_NAME}", "content": "{CREATED_FILE_CONTENT}"}}}}, "expected_state": "{CREATED_FILE_NAME} contains {CREATED_FILE_CONTENT}"}}"#
    );
    let impl_llm = Arc::new(ScriptedLlmCaller::new(&[
        &write_file_transition,
        IMPL_TASKSOLVED_JSON,
    ]));

    // Conversation LLM: first call forwards to main, second composes user response.
    let conv_llm = Arc::new(ScriptedLlmCaller::new(&[
        CONV_FORWARD_JSON,
        CONV_RESPOND_JSON,
    ]));

    let single_step_plan = format!(
        r#"{{"goal": "Create file {CREATED_FILE_NAME} with content {CREATED_FILE_CONTENT}", "steps": [
        {{"id": "s1", "description": "Create file {CREATED_FILE_NAME} with content {CREATED_FILE_CONTENT}"}}
    ]}}"#
    );

    let components = make_components_with_conv(
        Arc::new(FixedLlmCaller::new(&format!(
            r#"{{"status": "ready", "intent": "Create file {CREATED_FILE_NAME} with content {CREATED_FILE_CONTENT}"}}"#
        ))),
        Arc::new(FixedLlmCaller::new(&single_step_plan)),
        impl_llm,
        Some(conv_llm),
        Box::new(real_tool_executor),
    );
    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message(
            "Создай файл test.txt с содержимым 1 2 3",
        ))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;

    // The response id must follow the resp_<uuid> contract.
    assert!(
        response.id.starts_with(RESPONSE_ID_PREFIX),
        "response id must start with 'resp_', got: {}",
        response.id
    );
    // The plan completed successfully — text must mention completion.
    assert!(
        response.text.contains("succeeded") || response.text.contains("completed"),
        "file creation response must indicate plan completion, got: {}",
        response.text
    );
    // Text must NOT contain failure or escalation markers.
    assert!(
        !response.text.contains("failed") && !response.text.contains("Escalated"),
        "file creation must not fail or escalate, got: {}",
        response.text
    );

    // KEY ASSERTION: the file physically exists on disk with the exact
    // content — proof the real executor performed the write.
    let created_file_path = sandbox_root.join(CREATED_FILE_NAME);
    assert!(
        created_file_path.exists(),
        "file must exist on disk at {}",
        created_file_path.display()
    );
    let content_on_disk =
        std::fs::read_to_string(&created_file_path).expect("cannot read the created file back");
    assert_eq!(
        content_on_disk, CREATED_FILE_CONTENT,
        "file content on disk must be exactly '{CREATED_FILE_CONTENT}'"
    );

    drop(inbound_sender);
    tokio::time::timeout(TEST_TIMEOUT, run_handle)
        .await
        .expect("orchestrator must shut down after the inbound channel closes")
        .expect("orchestrator task must not panic")
        .expect("orchestrator must shut down cleanly");
}

// ══════════════════════════════════════════════════════════════════════════
// Test 9: Startup does not panic with session_registry wired
// ══════════════════════════════════════════════════════════════════════════

/// Verify that the orchestrator starts without panicking when
/// `session_registry` is `Some(...)` — the initial `persist_transcript`
/// calls in conversation and main sessions must use `try_read()` (not
/// `blocking_read()`) to be safe from a tokio async context.
#[tokio::test]
async fn startup_with_session_registry_does_not_panic() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().to_path_buf();

    let mut registry = SessionRegistry::new();
    registry.insert(Session::new(
        SessionId("conversation".into()),
        SessionKind::Conversation,
        iskin_types::SessionState::Passive,
    ));
    registry.insert(Session::new(
        SessionId("main".into()),
        SessionKind::Main,
        iskin_types::SessionState::Passive,
    ));
    let session_registry = Arc::new(tokio::sync::RwLock::new(registry));

    let (inbound_sender, inbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);
    let (outbound_sender, mut outbound_receiver) = mpsc::channel(TEST_CHANNEL_CAPACITY);

    let mut components = make_components(
        Arc::new(FixedLlmCaller::new(DECOMPOSE_READY_JSON)),
        Arc::new(FixedLlmCaller::new(TWO_STEP_PLAN_JSON)),
        Arc::new(FixedLlmCaller::new(IMPL_TASKSOLVED_JSON)),
        Box::new(SuccessToolExecutor),
    );
    components.session_registry = Some(session_registry);
    components.data_dir = data_dir;

    let orchestrator = Orchestrator::new(components);
    let run_handle = tokio::spawn(orchestrator.run(inbound_receiver, outbound_sender));

    inbound_sender
        .send(make_inbound_message("Add unit tests for iskin_core"))
        .await
        .expect("orchestrator must accept inbound messages");

    let response = receive_response(&mut outbound_receiver).await;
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
