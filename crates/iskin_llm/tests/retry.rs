// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration test: LLM retry behaviour on network errors.
//!
//! Tests retry-with-backoff by pointing at an unreachable endpoint.
//! In test mode BASE_DELAY_SECS = 0, so these run fast (<1s each).

use std::sync::Arc;

use iskin_llm::DeepSeekClient;
use iskin_types::config::LayerSettings;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest};

#[tokio::test]
async fn retry_exhausted_returns_unavailable() {
    let settings = Arc::new(LayerSettings::test_default());
    let client = DeepSeekClient::new("test-key".to_string(), settings)
        .expect("client construction must succeed")
        .with_base_url("https://127.0.0.1:1".to_string());

    let result = client
        .call(LlmRequest::from_prompt("hello".to_string()))
        .await;

    match result {
        Err(IskinError::Unavailable(msg)) => {
            assert!(
                msg.contains("unavailable after 3 attempts"),
                "expected 'unavailable after 3 attempts' in message, got: {msg}"
            );
        }
        other => panic!("expected IskinError::Unavailable, got: {other:?}"),
    }
}

#[tokio::test]
async fn retry_makes_exactly_three_attempts() {
    let settings = Arc::new(LayerSettings::test_default());
    let client = DeepSeekClient::new("test-key".to_string(), settings)
        .expect("client construction must succeed")
        .with_base_url("https://127.0.0.1:1".to_string());

    let result = client
        .call(LlmRequest::from_prompt("test".to_string()))
        .await;

    match result {
        Err(IskinError::Unavailable(msg)) => {
            assert!(msg.contains("unavailable after 3 attempts"), "got: {msg}");
            assert!(
                msg.contains("attempt 3/3"),
                "last error should reference attempt 3/3, got: {msg}"
            );
        }
        other => panic!("expected IskinError::Unavailable, got: {other:?}"),
    }
}
