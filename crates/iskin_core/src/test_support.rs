//! Shared mock implementations for `iskin_core` unit tests (TR1 type 1).
//!
//! All mocks are `Send` so the orchestrator can move them into its
//! implementation worker thread.

use std::collections::HashMap;
use std::sync::Arc;

use iskin_types::config::Limits;
use iskin_types::traits::{
    EntityGraph, FactStore, LlmCaller, LlmRequest, LlmResponse, ToolExecutor,
};
use iskin_types::{Action, ActionResult, Fact, FactId, IskinError};

pub(crate) const VALID_READ_FILE_JSON: &str = r#"{"action": {"ReadFile": {"path": "/tmp/test.txt"}}, "expected_state": "File /tmp/test.txt is readable"}"#;

pub(crate) const VALID_WRITE_FILE_JSON: &str = r#"{"action": {"WriteFile": {"path": "/tmp/out.txt", "content": "hello"}}, "expected_state": "File /tmp/out.txt contains hello"}"#;

pub(crate) struct MockFactStore {
    facts: HashMap<FactId, Fact>,
    next_id: u64,
}

impl MockFactStore {
    pub(crate) fn new() -> Self {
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

impl LlmCaller for MockLlmCaller {
    fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Ok(LlmResponse {
            text: self.response.clone(),
            thinking: None,
        })
    }
}

/// LLM caller that always produces an error.
pub(crate) struct MockLlmCallerError;

impl LlmCaller for MockLlmCallerError {
    fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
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
        Ok(ActionResult::ReadFile(String::new()))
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

pub(crate) fn test_limits() -> Arc<Limits> {
    Arc::new(Limits::test_default())
}
