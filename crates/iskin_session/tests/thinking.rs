// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration test: Thinking blocks in transcript + LLM message rendering.
//!
//! Verifies that model_thinking entries appear before model_message,
//! and that to_llm_messages() correctly propagates reasoning_content.

use std::sync::Arc;

use iskin_session::{
    run_one_step, MessageVariant, Session, SessionId, SessionKind, SessionMode, StepOutcome,
};
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};
use iskin_types::{SessionState, ToolRegistry};
use tokio::sync::RwLock;

/// Mock LLM that returns a fixed response with thinking content.
struct ThinkingMock {
    text: String,
    thinking: Option<String>,
    tool_calls: Vec<iskin_types::traits::ToolCall>,
}

#[async_trait::async_trait]
impl LlmCaller for ThinkingMock {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Ok(LlmResponse {
            text: self.text.clone(),
            thinking: self.thinking.clone(),
            tool_calls: self.tool_calls.clone(),
        })
    }
}

#[tokio::test]
async fn thinking_blocks_appear_in_transcript() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    iskin_config::try_set_storage_path(temp_dir.path().to_path_buf());
    iskin_config::set_workspace_path(temp_dir.path().to_path_buf());

    let mock_llm: Arc<dyn LlmCaller + Send + Sync> = Arc::new(ThinkingMock {
        text: "Hello, human!".to_string(),
        thinking: Some("Let me think about how to respond to 'hello'...".to_string()),
        tool_calls: vec![],
    });
    let tools = Arc::new(ToolRegistry::new());
    let on_complete: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

    let mut session = Session::new(
        SessionId("thinking-test".into()),
        SessionKind::new(SessionKind::CONVERSATION),
        SessionState::Running,
        SessionMode::Dialogue,
    )
    .with_runtime(mock_llm, tools, on_complete, None);
    session.system_prompt = "You are an AI.".to_string();

    session
        .push_and_persist(MessageVariant::User {
            text: "hello".to_string(),
        })
        .expect("push_and_persist");

    let session_ptr = Arc::new(RwLock::new(session));

    let outcome = run_one_step(&session_ptr).await;
    assert_eq!(
        outcome,
        StepOutcome::Complete,
        "session should stop after text-only response"
    );

    let session_guard = session_ptr.read().await;
    let messages = &session_guard.messages;

    assert_eq!(
        messages.len(),
        3,
        "expected 3 entries (User, Thinking, Model), got {}: {:?}",
        messages.len(),
        messages
            .iter()
            .map(|m| m.variant.role_prefix())
            .collect::<Vec<_>>()
    );

    assert!(matches!(messages[0].variant, MessageVariant::User { .. }));

    let thinking_text = match &messages[1].variant {
        MessageVariant::ModelThinking { text } => text.clone(),
        other => panic!(
            "entry 1 must be ModelThinking, got: {}",
            other.role_prefix()
        ),
    };
    assert!(!thinking_text.is_empty());
    assert!(thinking_text.contains("Let me think"));

    match &messages[2].variant {
        MessageVariant::ModelMessage { text } => assert_eq!(text, "Hello, human!"),
        other => panic!("entry 2 must be ModelMessage, got: {}", other.role_prefix()),
    }

    // Verify to_llm_messages() propagates reasoning_content.
    let llm_msgs = session_guard.to_llm_messages();
    assert_eq!(llm_msgs.len(), 3);
    assert_eq!(llm_msgs[2].content, "Hello, human!");
    assert_eq!(
        llm_msgs[2].reasoning_content.as_deref(),
        Some("Let me think about how to respond to 'hello'..."),
    );
}
