//! Mock LLM provider -- returns pre-loaded responses from a global queue.
//!
//! For integration tests: push responses via [`push`], then configure
//! `api.json` with `"provider": "mock"`. The binary will consume them
//! in order. When the queue is empty, returns an error.
//!
//! This is intentionally simplistic -- a global singleton with a Mutex.
//! It will be replaced with proper dependency injection when needed.

use std::sync::Mutex;

use iskin_logger::ExpectLog;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};

static QUEUE: Mutex<Vec<LlmResponse>> = Mutex::new(Vec::new());

/// Push a response onto the end of the mock queue.
/// Responses are consumed in FIFO order by [`MockCaller::call`].
pub fn push(response: LlmResponse) {
    QUEUE
        .lock()
        .expect_log("mock QUEUE mutex poisoned")
        .push(response);
}

/// Clear the mock queue. Useful for test setup.
pub fn clear() {
    QUEUE.lock().expect_log("mock QUEUE mutex poisoned").clear();
}

/// How many responses remain in the queue.
pub fn remaining() -> usize {
    QUEUE.lock().expect_log("mock QUEUE mutex poisoned").len()
}

/// LLM caller that drains the global mock queue.
pub struct MockCaller;

#[async_trait::async_trait]
impl LlmCaller for MockCaller {
    async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
        let mut queue = QUEUE.lock().expect_log("mock QUEUE mutex poisoned");
        if queue.is_empty() {
            return Err(IskinError::Llm(
                "mock provider: no more responses in queue".to_string(),
            ));
        }
        Ok(queue.remove(0))
    }
}
