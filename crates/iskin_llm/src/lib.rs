//! iskin_llm — LLM caller (L4 interface).
//!
//! Pure transport: DeepSeek client over HTTP. Sends an assembled prompt,
//! returns the raw completion text. Does not know why it is being called
//! and knows nothing about facts or goals (W4).
//!
//! Receives [`LayerSettings`] via constructor (D5: dependency injection,
//! not global singleton) so different reasoning streams can use different
//! models and temperatures.

use std::sync::Arc;
use std::time::Duration;

use iskin_types::config::LayerSettings;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};
use serde::{Deserialize, Serialize};

const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const ROLE_USER: &str = "user";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One message in the chat-completions wire format (request and response).
#[derive(Debug, Serialize, Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

/// Request body for the DeepSeek `/v1/chat/completions` endpoint.
#[derive(Debug, Serialize)]
struct ChatCompletionRequestBody {
    model: String,
    messages: Vec<ChatMessage>,
    max_tokens: u32,
    /// Temperature [0.0, 2.0]. Provided by the caller's [`LayerSettings`].
    temperature: f64,
}

/// Response body from the DeepSeek `/v1/chat/completions` endpoint.
/// Only the fields the transport needs; unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct ChatCompletionResponseBody {
    choices: Vec<ChatCompletionChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    message: ChatMessage,
}

/// HTTP client for the DeepSeek chat-completions API.
pub struct DeepSeekClient {
    api_key: String,
    base_url: String,
    /// Injected layer settings (model, temperature, thinking level).
    /// Arc so the caller holds a single copy across many streams.
    settings: Arc<LayerSettings>,
    http_client: reqwest::blocking::Client,
}

impl DeepSeekClient {
    /// Creates a client with the default DeepSeek base URL and a 60-second
    /// request timeout. Fails only if the underlying HTTP client (TLS
    /// backend) cannot be initialized.
    ///
    /// `settings` come from the caller's config — injected, not global (D5).
    pub fn new(api_key: String, settings: Arc<LayerSettings>) -> Result<Self, IskinError> {
        let http_client = reqwest::blocking::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|build_error| {
                IskinError::Llm(format!("failed to build HTTP client: {build_error}"))
            })?;
        Ok(Self {
            api_key,
            base_url: DEFAULT_BASE_URL.to_string(),
            settings,
            http_client,
        })
    }
}

impl LlmCaller for DeepSeekClient {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        if request.prompt.trim().is_empty() {
            return Err(IskinError::Llm("prompt is empty".to_string()));
        }

        let request_body = build_chat_completion_request_body(&self.settings, &request.prompt);
        let endpoint_url = format!("{}{}", self.base_url, CHAT_COMPLETIONS_PATH);

        let http_response = self
            .http_client
            .post(&endpoint_url)
            .bearer_auth(&self.api_key)
            .json(&request_body)
            .send()
            .map_err(|send_error| IskinError::Llm(format!("request failed: {send_error}")))?;

        let status_code = http_response.status().as_u16();
        let response_body_text = http_response.text().map_err(|read_error| {
            IskinError::Llm(format!("failed to read response body: {read_error}"))
        })?;

        interpret_http_response(status_code, &response_body_text)
    }
}

/// Builds the wire-format request body for a single-turn user prompt.
/// Model and temperature come from the injected settings.
///
/// TODO: wire up `settings.thinking` once DeepSeek's `reasoning_effort`
/// parameter is exposed in the API model independently of model selection.
fn build_chat_completion_request_body(
    settings: &LayerSettings,
    prompt: &str,
) -> ChatCompletionRequestBody {
    ChatCompletionRequestBody {
        model: settings.model.clone(),
        messages: vec![ChatMessage {
            role: ROLE_USER.to_string(),
            content: prompt.to_string(),
        }],
        max_tokens: DEFAULT_MAX_TOKENS,
        temperature: settings.temperature,
    }
}

/// Maps an HTTP status + body into a typed result: non-2xx becomes an
/// `IskinError::Llm`, a 2xx body is parsed as a chat completion.
fn interpret_http_response(
    status_code: u16,
    response_body_text: &str,
) -> Result<LlmResponse, IskinError> {
    const HTTP_SUCCESS_RANGE: std::ops::Range<u16> = 200..300;
    if !HTTP_SUCCESS_RANGE.contains(&status_code) {
        return Err(IskinError::Llm(format!(
            "HTTP {status_code}: {response_body_text}"
        )));
    }
    parse_chat_completion_response_body(response_body_text)
}

/// Parses a successful chat-completions response body and extracts
/// `choices[0].message.content`.
fn parse_chat_completion_response_body(
    response_body_text: &str,
) -> Result<LlmResponse, IskinError> {
    let response_body: ChatCompletionResponseBody = serde_json::from_str(response_body_text)
        .map_err(|parse_error| IskinError::Llm(format!("parse error: {parse_error}")))?;
    let first_choice =
        response_body.choices.into_iter().next().ok_or_else(|| {
            IskinError::Llm("parse error: response contains no choices".to_string())
        })?;
    Ok(LlmResponse {
        text: first_choice.message.content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_request_body_with_default_settings() {
        let settings = LayerSettings::test_default();
        let request_body = build_chat_completion_request_body(&settings, "hello world");
        let request_body_json =
            serde_json::to_value(&request_body).expect("request body must serialize");
        assert_eq!(
            request_body_json,
            serde_json::json!({
                "model": "deepseek-chat",
                "messages": [{"role": "user", "content": "hello world"}],
                "max_tokens": 4096,
                "temperature": 0.0
            })
        );
    }

    #[test]
    fn test_build_request_body_uses_injected_model_and_temperature() {
        let settings = LayerSettings {
            model: "deepseek-reasoner".to_string(),
            thinking: iskin_types::config::ThinkingLevel::High,
            temperature: 0.7,
        };
        let request_body = build_chat_completion_request_body(&settings, "test");
        let request_body_json =
            serde_json::to_value(&request_body).expect("request body must serialize");
        assert_eq!(
            request_body_json,
            serde_json::json!({
                "model": "deepseek-reasoner",
                "messages": [{"role": "user", "content": "test"}],
                "max_tokens": 4096,
                "temperature": 0.7
            })
        );
    }

    #[test]
    fn test_parse_success_response() {
        let response_body_text = r#"{
            "id": "chatcmpl-123",
            "object": "chat.completion",
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": "The answer is 42."},
                    "finish_reason": "stop"
                }
            ],
            "usage": {"prompt_tokens": 10, "completion_tokens": 7, "total_tokens": 17}
        }"#;
        let llm_response = interpret_http_response(200, response_body_text)
            .expect("valid response body must parse");
        assert_eq!(llm_response.text, "The answer is 42.");
    }

    #[test]
    fn test_parse_error_response() {
        let error_body_text = r#"{"error": {"message": "Invalid API key"}}"#;
        let call_error = interpret_http_response(401, error_body_text)
            .expect_err("non-2xx status must be an error");
        match call_error {
            IskinError::Llm(error_message) => {
                assert!(error_message.contains("HTTP 401"), "got: {error_message}");
                assert!(
                    error_message.contains("Invalid API key"),
                    "got: {error_message}"
                );
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }

    #[test]
    fn test_parse_malformed_response() {
        let malformed_body_text = "not json at all";
        let parse_error = interpret_http_response(200, malformed_body_text)
            .expect_err("malformed JSON must be an error");
        match parse_error {
            IskinError::Llm(error_message) => {
                assert!(
                    error_message.contains("parse error"),
                    "got: {error_message}"
                );
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }

    #[test]
    fn test_parse_response_with_no_choices() {
        let empty_choices_body_text = r#"{"choices": []}"#;
        let parse_error = interpret_http_response(200, empty_choices_body_text)
            .expect_err("response without choices must be an error");
        match parse_error {
            IskinError::Llm(error_message) => {
                assert!(error_message.contains("no choices"), "got: {error_message}");
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }

    #[test]
    fn test_call_rejects_empty_prompt() {
        let settings = Arc::new(LayerSettings::test_default());
        let client = DeepSeekClient::new("test-key".to_string(), settings)
            .expect("client construction must succeed");
        let call_error = client
            .call(LlmRequest {
                prompt: "   ".to_string(),
            })
            .expect_err("empty prompt must be rejected before any HTTP call");
        match call_error {
            IskinError::Llm(error_message) => {
                assert!(error_message.contains("empty"), "got: {error_message}");
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }
}
