// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration tests for the self-contained Session runner.
//!
//! Covers the one-shot runner contract:
//! - an idle session never calls the LLM on its own;
//! - `send_message` atomically queues + spawns exactly one runner;
//! - dialogue sessions stop on a text-only reply; internal sessions treat
//!   text-only as an anomaly and feed back the completion tool;
//! - tool calls execute in order, feed results back, and terminal tools
//!   fire `on_complete` exactly once;
//! - a message landing mid-call is not lost; concurrent senders spawn a
//!   single runner.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use iskin_session::{
    MessageVariant, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::tool::{Tool, ToolHandler, ToolOutput, ToolRegistry};
use iskin_types::traits::{
    IskinError, LlmCaller, LlmRequest, LlmResponse, ToolCall, ToolCallFunction,
};
use iskin_types::SessionState;
use tokio::sync::Notify;

// ── Storage / workspace paths (set once per process) ───────────────

static SETUP: OnceLock<tempfile::TempDir> = OnceLock::new();

fn setup() -> &'static std::path::Path {
    SETUP
        .get_or_init(|| {
            let dir = tempfile::TempDir::new().expect("tempdir");
            iskin_config::try_set_storage_path(dir.path().to_path_buf());
            iskin_config::set_workspace_path(dir.path().to_path_buf());
            dir
        })
        .path()
}

/// Poll `cond` until it returns true or a 5s deadline passes.
async fn wait_until<F, Fut>(mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if cond().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("wait_until: condition never became true within 5s");
}

// ── Mock LLM ───────────────────────────────────────────────────────

/// A scripted LLM that pops responses from a queue and counts calls.
///
/// `started` / `release` (both optional) coordinate the "message during an
/// in-flight call" test: the FIRST call notifies `started` then awaits
/// `release` before returning.
struct ScriptedLlm {
    script: Mutex<VecDeque<LlmResponse>>,
    calls: AtomicUsize,
    started: Option<Arc<Notify>>,
    release: Option<Arc<Notify>>,
}

impl ScriptedLlm {
    fn new(script: Vec<LlmResponse>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            calls: AtomicUsize::new(0),
            started: None,
            release: None,
        }
    }

    fn with_gate(started: Arc<Notify>, release: Arc<Notify>, script: Vec<LlmResponse>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            calls: AtomicUsize::new(0),
            started: Some(started),
            release: Some(release),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl LlmCaller for ScriptedLlm {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            if let Some(started) = &self.started {
                started.notify_one();
            }
            if let Some(release) = &self.release {
                release.notified().await;
            }
        }
        Ok(self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("mock script exhausted"))
    }
}

// ── Mock tool handler ──────────────────────────────────────────────

struct TestTool {
    name: String,
    terminal: bool,
}

#[async_trait::async_trait]
impl ToolHandler for TestTool {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        if self.terminal {
            Ok(ToolOutput::terminal(format!("{}: done", self.name)))
        } else {
            Ok(ToolOutput::new(format!("{}: done", self.name)))
        }
    }
}

fn test_tool(name: &str, terminal: bool) -> Tool {
    Tool {
        name: name.into(),
        description: format!("test tool {name}"),
        arguments: vec![],
        handler: Box::new(TestTool {
            name: name.to_string(),
            terminal,
        }),
    }
}

fn registry_with(tools: &[(&str, bool)]) -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new();
    for (name, terminal) in tools {
        reg.register(test_tool(name, *terminal));
    }
    Arc::new(reg)
}

// ── Response builders ──────────────────────────────────────────────

fn text_response(text: &str) -> LlmResponse {
    LlmResponse {
        text: text.into(),
        thinking: None,
        tool_calls: vec![],
    }
}

fn tool_response(name: &str, id: &str) -> LlmResponse {
    LlmResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCall {
            id: id.into(),
            call_type: "function".into(),
            function: ToolCallFunction {
                name: name.into(),
                arguments: "{}".into(),
            },
        }],
    }
}

// ── Session builders ───────────────────────────────────────────────

fn dialogue_session(
    reg: &SessionRegistry,
    id: &str,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    on_complete: Arc<dyn Fn() + Send + Sync>,
) -> SessionId {
    let tools = Arc::new(ToolRegistry::new());
    let mut session = Session::new(
        SessionId(id.into()),
        SessionKind::new(SessionKind::CONVERSATION),
        SessionState::Idle,
        SessionMode::Dialogue,
    )
    .with_runtime(llm, tools, on_complete, None);
    session.system_prompt = "You are an AI.".to_string();
    let sid = session.id.clone();
    reg.insert(session);
    sid
}

fn internal_session(
    reg: &SessionRegistry,
    id: &str,
    tools: Arc<ToolRegistry>,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    on_complete: Arc<dyn Fn() + Send + Sync>,
) -> SessionId {
    let mut session = Session::new(
        SessionId(id.into()),
        SessionKind::new(SessionKind::IMPLEMENTATION),
        SessionState::Running,
        SessionMode::Internal,
    )
    .with_runtime(llm, tools, on_complete, None);
    session.system_prompt = "You are an AI.".to_string();
    let sid = session.id.clone();
    reg.insert(session);
    sid
}

async fn send(reg: &SessionRegistry, sid: &SessionId, text: &str) {
    let ptr = reg.get(sid).unwrap();
    ptr.read()
        .await
        .send_message(MessageVariant::User { text: text.into() });
}

fn noop_complete() -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(|| {})
}

/// Coerce a concrete `Arc<ScriptedLlm>` into the trait object the session
/// needs, while keeping the concrete handle for assertions.
fn as_llm(scripted: &Arc<ScriptedLlm>) -> Arc<dyn LlmCaller + Send + Sync> {
    let coerced: Arc<dyn LlmCaller + Send + Sync> = scripted.clone();
    coerced
}

// ── Tests ──────────────────────────────────────────────────────────

#[tokio::test]
async fn tool_names_lists_registered_tools_sorted() {
    setup();
    let reg = SessionRegistry::new();
    let scripted = Arc::new(ScriptedLlm::new(vec![text_response("x")]));

    let mut tools = ToolRegistry::new();
    tools.register(test_tool("write", false));
    tools.register(test_tool("read", false));
    tools.register(test_tool("finish", true));

    let sid = internal_session(
        &reg,
        "tool-names",
        Arc::new(tools),
        as_llm(&scripted),
        noop_complete(),
    );

    let ptr = reg.get(&sid).unwrap();
    let names = ptr.read().await.tool_names();
    assert_eq!(
        names,
        vec![
            "finish".to_string(),
            "read".to_string(),
            "write".to_string()
        ],
        "tool_names must be sorted so the Web UI listing is stable"
    );
}

#[tokio::test]
async fn idle_session_does_not_call_llm() {
    setup();
    let reg = SessionRegistry::new();
    let scripted = Arc::new(ScriptedLlm::new(vec![text_response("x")]));

    dialogue_session(&reg, "idle", as_llm(&scripted), noop_complete());

    // Give any (incorrect) self-start a chance to fire.
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        scripted.call_count(),
        0,
        "idle session must not call the LLM"
    );
}

#[tokio::test]
async fn send_message_spawns_runner_and_processes_message() {
    setup();
    let reg = SessionRegistry::new();
    let scripted = Arc::new(ScriptedLlm::new(vec![text_response("hi")]));

    let sid = dialogue_session(&reg, "spawn", as_llm(&scripted), noop_complete());

    send(&reg, &sid, "hello").await;

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(scripted.call_count(), 1);

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    assert_eq!(guard.messages.len(), 2, "User + Model messages expected");
    assert!(matches!(
        guard.messages[0].variant,
        MessageVariant::User { .. }
    ));
    assert!(matches!(
        guard.messages[1].variant,
        MessageVariant::ModelMessage { .. }
    ));
}

#[tokio::test]
async fn dialogue_text_only_reply_completes_and_goes_idle() {
    setup();
    let reg = SessionRegistry::new();
    let scripted = Arc::new(ScriptedLlm::new(vec![text_response("done talking")]));

    let sid = dialogue_session(&reg, "dialogue", as_llm(&scripted), noop_complete());

    send(&reg, &sid, "question").await;
    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    assert_eq!(guard.state(), SessionState::Idle);
    assert!(matches!(
        guard.messages[1].variant,
        MessageVariant::ModelMessage { .. }
    ));
    assert_eq!(scripted.call_count(), 1);
}

#[tokio::test]
async fn internal_text_only_anomaly_feeds_back_and_recovers() {
    setup();
    let reg = SessionRegistry::new();
    let tools = registry_with(&[("finish", true)]);
    let scripted = Arc::new(ScriptedLlm::new(vec![
        text_response("oops I forgot to finish"),
        tool_response("finish", "call_finish"),
    ]));

    let sid = internal_session(&reg, "internal", tools, as_llm(&scripted), noop_complete());

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(
        scripted.call_count(),
        2,
        "anomaly must be retried with feedback"
    );

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    assert_eq!(guard.state(), SessionState::Idle);

    let has_feedback = guard
        .messages
        .iter()
        .any(|m| matches!(&m.variant, MessageVariant::System { text } if text.contains("completion tool")));
    assert!(
        has_feedback,
        "anomaly feedback must remind the LLM to finish"
    );
}

#[tokio::test]
async fn multiple_tool_calls_execute_in_order() {
    setup();
    let reg = SessionRegistry::new();
    let tools = registry_with(&[("a", false), ("b", false), ("c", true)]);
    let scripted = Arc::new(ScriptedLlm::new(vec![LlmResponse {
        text: String::new(),
        thinking: None,
        tool_calls: vec![
            ToolCall {
                id: "call_1".into(),
                call_type: "function".into(),
                function: ToolCallFunction {
                    name: "a".into(),
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                id: "call_2".into(),
                call_type: "function".into(),
                function: ToolCallFunction {
                    name: "b".into(),
                    arguments: "{}".into(),
                },
            },
            ToolCall {
                id: "call_3".into(),
                call_type: "function".into(),
                function: ToolCallFunction {
                    name: "c".into(),
                    arguments: "{}".into(),
                },
            },
        ],
    }]));

    let sid = internal_session(&reg, "multi", tools, as_llm(&scripted), noop_complete());

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;

    let tool_names: Vec<String> = guard
        .messages
        .iter()
        .filter_map(|m| match &m.variant {
            MessageVariant::ToolResult { tool, .. } => Some(tool.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_names,
        vec!["a".to_string(), "b".to_string(), "c".to_string()]
    );
}

#[tokio::test]
async fn non_terminal_tool_feeds_result_back_to_llm() {
    setup();
    let reg = SessionRegistry::new();
    let tools = registry_with(&[("read", false), ("finish", true)]);
    let scripted = Arc::new(ScriptedLlm::new(vec![
        tool_response("read", "call_read"),
        tool_response("finish", "call_finish"),
    ]));

    let sid = internal_session(&reg, "feed", tools, as_llm(&scripted), noop_complete());

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(
        scripted.call_count(),
        2,
        "non-terminal tool must feed back to a second call"
    );

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    assert!(guard
        .messages
        .iter()
        .any(|m| matches!(&m.variant, MessageVariant::ToolResult { tool, .. } if tool == "read")));
}

#[tokio::test]
async fn terminal_tool_fires_on_complete_once() {
    setup();
    let reg = SessionRegistry::new();
    let tools = registry_with(&[("finish", true)]);
    let scripted = Arc::new(ScriptedLlm::new(vec![tool_response(
        "finish",
        "call_finish",
    )]));

    let completed = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&completed);
    let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        flag.fetch_add(1, Ordering::SeqCst);
    });

    let sid = internal_session(&reg, "terminal", tools, as_llm(&scripted), on_complete);

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(
        completed.load(Ordering::SeqCst),
        1,
        "on_complete must fire exactly once"
    );
    assert_eq!(scripted.call_count(), 1);
}

#[tokio::test]
async fn message_during_llm_call_is_not_lost() {
    setup();
    let reg = SessionRegistry::new();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let scripted = Arc::new(ScriptedLlm::with_gate(
        Arc::clone(&started),
        Arc::clone(&release),
        vec![text_response("first"), text_response("second")],
    ));

    let sid = dialogue_session(&reg, "inflight", as_llm(&scripted), noop_complete());

    send(&reg, &sid, "one").await;

    // Wait until the runner's first LLM call is in flight.
    started.notified().await;

    // Land a second message while the first call is still blocked.
    send(&reg, &sid, "two").await;

    // Release the first call; the runner must notice the new pending message
    // and run a second LLM call.
    release.notify_one();

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(
        scripted.call_count(),
        2,
        "second message must trigger a second call"
    );

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    let user_count = guard
        .messages
        .iter()
        .filter(|m| matches!(m.variant, MessageVariant::User { .. }))
        .count();
    assert_eq!(
        user_count, 2,
        "both user messages must be in the transcript"
    );
}

#[tokio::test]
async fn concurrent_send_message_spawns_single_runner() {
    setup();
    let reg = SessionRegistry::new();
    let scripted = Arc::new(ScriptedLlm::new(vec![text_response("ok")]));

    let sid = dialogue_session(&reg, "concurrent", as_llm(&scripted), noop_complete());

    let ptr_a = reg.get(&sid).unwrap();
    let ptr_b = reg.get(&sid).unwrap();

    tokio::join!(
        async move {
            ptr_a
                .read()
                .await
                .send_message(MessageVariant::User { text: "a".into() });
        },
        async move {
            ptr_b
                .read()
                .await
                .send_message(MessageVariant::User { text: "b".into() });
        }
    );

    wait_until(|| async { reg.get(&sid).unwrap().read().await.state() == SessionState::Idle })
        .await;

    assert_eq!(
        scripted.call_count(),
        1,
        "exactly one runner must process both messages"
    );

    let ptr = reg.get(&sid).unwrap();
    let guard = ptr.read().await;
    let user_count = guard
        .messages
        .iter()
        .filter(|m| matches!(m.variant, MessageVariant::User { .. }))
        .count();
    assert_eq!(
        user_count, 2,
        "both messages must be drained by the single runner"
    );
}
