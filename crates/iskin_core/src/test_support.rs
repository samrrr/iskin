//! Shared mock implementations for `iskin_core` unit tests (TR1 type 1).
//!
//! All mocks are `Send` so the orchestrator can move them into its
//! implementation worker thread.

use std::sync::Arc;

use iskin_types::config::Limits;
use iskin_types::traits::{EntityGraph, LlmCaller, LlmRequest, LlmResponse, ToolExecutor};
use iskin_types::{Action, ActionResult, IskinError};

pub(crate) const VALID_READ_FILE_JSON: &str = r#"{"action": {"read": {"path": "/tmp/test.txt"}}, "expected_state": "File /tmp/test.txt is readable"}"#;

pub(crate) const VALID_WRITE_FILE_JSON: &str = r#"{"action": {"write": {"path": "/tmp/out.txt", "content": "hello"}}, "expected_state": "File /tmp/out.txt contains hello"}"#;

/// LLM caller that returns a fixed text response.
pub(crate) struct MockLlmCaller {
    response: String,
}

impl MockLlmCaller {
    pub(crate) fn new(response_text: &str) -> Self {
        Self {
            response: response_text.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl LlmCaller for MockLlmCaller {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Ok(LlmResponse {
            text: self.response.clone(),
            thinking: None,
            tool_calls: Vec::new(),
        })
    }
}

/// LLM caller that always produces an error.
pub(crate) struct MockLlmCallerError;

#[async_trait::async_trait]
impl LlmCaller for MockLlmCallerError {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Err(IskinError::Llm("mock LLM failure".to_string()))
    }
}

/// Tool executor that records every action and returns a fixed ok result.
pub(crate) struct MockToolExecutor {
    calls: Vec<Action>,
}

impl MockToolExecutor {
    pub(crate) fn new() -> Self {
        Self { calls: Vec::new() }
    }
}

impl ToolExecutor for MockToolExecutor {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
        self.calls.push(action.clone());
        Ok(ActionResult::Read(String::new()))
    }
}

/// Entity graph that returns no neighbors for any query.
pub(crate) struct MockEntityGraph;

impl EntityGraph for MockEntityGraph {
    fn related(
        &self,
        _id: iskin_types::EntityId,
        _relation: &str,
    ) -> Result<Vec<iskin_types::EntityId>, IskinError> {
        Ok(Vec::new())
    }

    fn neighbors(
        &self,
        _id: iskin_types::EntityId,
    ) -> Result<Vec<iskin_types::EntityId>, IskinError> {
        Ok(Vec::new())
    }
}

#[allow(dead_code)]
pub(crate) fn test_limits() -> Arc<Limits> {
    Arc::new(Limits::test_default())
}
