//! Shared mock implementations for `iskin_core` unit tests (TR1 type 1).
//!
//! All mocks are `Send` so the orchestrator can move them into its
//! implementation worker thread.

use iskin_types::traits::{LlmCaller, LlmRequest, LlmResponse};
use iskin_types::IskinError;

/// LLM caller that returns a fixed text response.
pub(crate) struct MockLlmCaller {
    response: String,
    tool_calls: Vec<iskin_types::traits::ToolCall>,
}

impl MockLlmCaller {
    pub(crate) fn new(response_text: &str) -> Self {
        Self {
            response: response_text.to_string(),
            tool_calls: Vec::new(),
        }
    }

    pub(crate) fn with_tool_call(tool_name: &str) -> Self {
        use iskin_types::traits::ToolCall;
        use iskin_types::traits::ToolCallFunction;
        Self {
            response: format!("Calling {tool_name}"),
            tool_calls: vec![ToolCall {
                id: "call_1".to_string(),
                call_type: "function".to_string(),
                function: ToolCallFunction {
                    name: tool_name.to_string(),
                    arguments: "{}".to_string(),
                },
            }],
        }
    }
}

#[async_trait::async_trait]
impl LlmCaller for MockLlmCaller {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        Ok(LlmResponse {
            text: self.response.clone(),
            thinking: None,
            tool_calls: self.tool_calls.clone(),
        })
    }
}
