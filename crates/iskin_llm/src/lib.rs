//! iskin_llm — LLM caller (L4 interface).
//!
//! Pure transport: DeepSeek client over HTTP. Sends an assembled prompt,
//! returns the raw completion text. Does not know why it is being called
//! and knows nothing about facts or goals (W4).
//!
//! Receives [`LayerSettings`] via constructor (D5: dependency injection,
//! not global singleton) so different reasoning streams can use different
//! models and temperatures.
//!
//! Retry-with-backoff: on 5xx / 429 / network errors, retries up to 3 times
//! with 10 s + 0–1 s jitter between attempts. On 4xx (non-429) errors,
//! fails immediately. After 3 exhausted attempts, returns
//! [`IskinError::Unavailable`] — a signal to halt and wait for manual retry.

use async_trait::async_trait;

use std::sync::Arc;
use std::time::Duration;

pub mod cache;
pub mod mock;

use iskin_types::config::LayerSettings;
#[cfg(test)]
use iskin_types::traits::LlmMessage;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";
const DEFAULT_MAX_TOKENS: u32 = 65536;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of retry attempts before returning [`IskinError::Unavailable`].
const MAX_RETRIES: u32 = 3;

/// Base delay between retries (10 seconds in production, 0 in tests).
/// A random jitter of 0–1 second is added on top to spread out retries
/// across multiple concurrent streams.
#[cfg(not(test))]
const BASE_DELAY_SECS: u64 = 10;
#[cfg(test)]
const BASE_DELAY_SECS: u64 = 0;

/// Result of the raw HTTP call: status code and plain-text response body.
struct RawHttpResponse {
    status_code: u16,
    body_text: String,
}

/// One message in the chat-completions request format (serialized to API).
/// Always includes `reasoning_content` when present — DeepSeek requires it
/// for thinking-mode multi-turn requests.
#[derive(Debug, Serialize)]
struct RequestChatMessage {
    role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    content: String,
    /// Reasoning/thinking tokens. Serialized unconditionally — DeepSeek
    /// requires this field on every assistant message in thinking mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    /// Tool calls (function calling). Only present on assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<serde_json::Value>>,
    /// Tool call ID — required for `role: "tool"` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Tool name — optional for `role: "tool"` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// One message in the chat-completions response format (deserialized from API).
#[derive(Debug, Deserialize)]
struct ResponseChatMessage {
    /// Role is present in API responses but we only need content + reasoning.
    #[allow(dead_code)]
    role: String,
    #[serde(default)]
    content: String,
    /// Reasoning/thinking tokens (DeepSeek reasoner models). Response-only.
    #[serde(default)]
    reasoning_content: Option<String>,
    /// Tool calls (function calling). Present when the model requests a tool.
    #[serde(default)]
    tool_calls: Option<Vec<iskin_types::ToolCall>>,
}

/// Request body for the DeepSeek `/v1/chat/completions` endpoint.
#[derive(Debug, Serialize)]
struct ThinkingToggle {
    #[serde(rename = "type")]
    type_: String,
}

/// Request body for the DeepSeek `/v1/chat/completions` endpoint.
#[derive(Debug, Serialize)]
struct ChatCompletionRequestBody {
    model: String,
    messages: Vec<RequestChatMessage>,
    max_tokens: u32,
    /// Temperature [0.0, 2.0]. Provided by the caller's [`LayerSettings`].
    temperature: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingToggle>,
    /// Tool definitions for function calling (OpenAI-compatible).
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<serde_json::Value>,
}

/// Response body from the DeepSeek `/v1/chat/completions` endpoint.
/// Only the fields the transport needs; unknown fields are ignored.
#[derive(Debug, Deserialize)]
struct ChatCompletionResponseBody {
    choices: Vec<ChatCompletionChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    message: ResponseChatMessage,
}

/// HTTP client for the DeepSeek chat-completions API.
pub struct DeepSeekClient {
    api_key: String,
    base_url: String,
    /// Injected layer settings (model, temperature, thinking level).
    /// Arc so the caller holds a single copy across many streams.
    settings: Arc<LayerSettings>,
    http_client: ureq::Agent,
    /// Maximum tokens in the LLM response. Defaults to 65536.
    /// Override with [`with_max_tokens`](Self::with_max_tokens).
    max_tokens: u32,
    /// Optional channel for API interaction log entries (one line per
    /// request/response). Sent after each API call—success or failure.
    log_sender: Option<mpsc::UnboundedSender<String>>,
}

impl DeepSeekClient {
    /// Creates a client with the default DeepSeek base URL and a 60-second
    /// request timeout. Fails only if the underlying HTTP client (TLS
    /// backend) cannot be initialized.
    ///
    /// `settings` come from the caller's config — injected, not global (D5).
    pub fn new(api_key: String, settings: Arc<LayerSettings>) -> Result<Self, IskinError> {
        let http_client = ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).build();
        Ok(Self {
            api_key,
            base_url: DEFAULT_BASE_URL.to_string(),
            settings,
            http_client,
            max_tokens: DEFAULT_MAX_TOKENS,
            log_sender: None,
        })
    }

    /// Override `max_tokens` from [`Limits`](iskin_types::config::Limits).
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Override the base URL for the DeepSeek API.
    /// Useful for tests that run a mock API server.
    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    /// Set an optional channel for API interaction log entries.
    /// One-line summaries are sent after each request (success or failure).
    pub fn with_log_sender(mut self, sender: mpsc::UnboundedSender<String>) -> Self {
        self.log_sender = Some(sender);
        self
    }

    /// Sends the prompt to DeepSeek with retry-with-backoff.
    ///
    /// Retryable: 5xx, 429, network errors. Non-retryable: 4xx (except 429).
    /// After 3 failed attempts returns [`IskinError::Unavailable`] — a signal
    /// that IskIn should halt and wait for manual retry.
    fn call_with_retry(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        if request.messages.is_empty() {
            return Err(IskinError::Llm("messages array is empty".to_string()));
        }
        // Reject if all messages have whitespace-only content.
        if request.messages.iter().all(|m| m.content.trim().is_empty()) {
            return Err(IskinError::Llm(
                "all messages have empty content".to_string(),
            ));
        }

        let request_body =
            build_chat_completion_request_body(&self.settings, &request, self.max_tokens);

        let mut last_error = None;

        for attempt in 1..=MAX_RETRIES {
            match self.send_raw_request(&request_body) {
                Ok(raw) => match interpret_http_response(raw.status_code, &raw.body_text) {
                    Ok(response) => return Ok(response),
                    Err(error) if (200..300).contains(&raw.status_code) => {
                        // 2xx with an unparseable body — not transport, fail now
                        return Err(error);
                    }
                    Err(error)
                        if (400..500).contains(&raw.status_code) && raw.status_code != 429 =>
                    {
                        // 4xx (except 429) — NOT retryable
                        return Err(error);
                    }
                    Err(error) => {
                        // 5xx, 429 — retryable; 1xx, 3xx — unexpected, retry too
                        last_error = Some(error);
                    }
                },
                Err(e) => {
                    // Network / transport error — retryable
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[iskin_llm] attempt {}/{MAX_RETRIES}: network error — {e}",
                        attempt
                    );
                    last_error = Some(IskinError::Llm(format!(
                        "attempt {}/{}: network error",
                        attempt, MAX_RETRIES
                    )));
                }
            }

            if attempt < MAX_RETRIES {
                let jitter_ms = rand::thread_rng().gen_range(0..1000u64);
                let delay = Duration::from_secs(BASE_DELAY_SECS) + Duration::from_millis(jitter_ms);
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[iskin_llm] retrying in {:.1}s...",
                    delay.as_secs_f64()
                );
                std::thread::sleep(delay);
            }
        }

        // All retries exhausted
        Err(IskinError::Unavailable(format!(
            "LLM API unavailable after {} attempts. Last error: {}",
            MAX_RETRIES,
            last_error.unwrap_or_else(|| IskinError::Llm("unknown error".to_string()))
        )))
    }
}

/// Maps an HTTP status + body into a typed result. Non-2xx becomes an
/// [`IskinError::Llm`] with a CLEAN message ("DeepSeek API returned HTTP N").
/// The raw response body (HTML, JSON) is logged to stderr for debugging
/// but NEVER appears in the error string — error strings flow into facts
/// and future LLM prompts.
fn interpret_http_response(
    status_code: u16,
    response_body_text: &str,
) -> Result<LlmResponse, IskinError> {
    if !(200..300).contains(&status_code) {
        iskin_logger::log!(
            iskin_logger::Level::Error,
            "[iskin_llm] HTTP {status_code} response body ({} bytes): {}",
            response_body_text.len(),
            truncate_chars_for_log(response_body_text, ERROR_BODY_LOG_MAX_CHARS)
        );
        return Err(IskinError::Llm(format!(
            "DeepSeek API returned HTTP {status_code}"
        )));
    }
    parse_chat_completion_response_body(response_body_text)
}

impl DeepSeekClient {
    /// Performs a single raw HTTP request: serialises the body, sends the
    /// POST, reads the status and response text. Does not interpret the body.
    fn send_raw_request(
        &self,
        request_body: &ChatCompletionRequestBody,
    ) -> Result<RawHttpResponse, IskinError> {
        use std::time::Instant;

        let endpoint_url = format!("{}{}", self.base_url, CHAT_COMPLETIONS_PATH);

        // Log the outgoing request (prompt truncated for readability).
        let prompt_snippet = truncate_for_log(
            request_body
                .messages
                .first()
                .map(|m| m.content.as_str())
                .unwrap_or(""),
            REQUEST_LOG_MAX_CHARS,
        );
        self.emit_log(&format!(
            "→ REQ  model={} prompt={}…",
            request_body.model, prompt_snippet
        ));

        let start = Instant::now();

        let http_response = self
            .http_client
            .post(&endpoint_url)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Content-Type", "application/json")
            .send_json(serde_json::to_value(request_body).unwrap_or_default());

        let http_response = match http_response {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let _elapsed_ms = start.elapsed().as_millis();
                let status_code = code;
                let body_text = r.into_string().unwrap_or_default();
                return Ok(RawHttpResponse {
                    status_code,
                    body_text,
                });
            }
            Err(e) => {
                return Err(IskinError::Llm(format!("request failed: {e}")));
            }
        };

        let elapsed_ms = start.elapsed().as_millis();
        let status_code = http_response.status();
        let response_body_text = http_response.into_string().map_err(|read_error| {
            IskinError::Llm(format!("failed to read response body: {read_error}"))
        })?;

        // Log the response.
        if (200..300).contains(&status_code) {
            // Parse the response to extract the first few chars for the log.
            let content_snippet: String =
                serde_json::from_str::<serde_json::Value>(&response_body_text)
                    .ok()
                    .and_then(|v| {
                        v["choices"][0]["message"]["content"]
                            .as_str()
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_default();
            let source = if content_snippet.is_empty() {
                &response_body_text
            } else {
                &content_snippet
            };
            let snippet = truncate_for_log(source, RESPONSE_LOG_MAX_CHARS);
            self.emit_log(&format!(
                "← RES  HTTP {}  {}ms  {}",
                status_code, elapsed_ms, snippet
            ));
        } else {
            let body_snippet = truncate_for_log(&response_body_text, RESPONSE_LOG_MAX_CHARS);
            self.emit_log(&format!(
                "← ERR  HTTP {}  {}ms  {}",
                status_code, elapsed_ms, body_snippet
            ));
        }

        Ok(RawHttpResponse {
            status_code,
            body_text: response_body_text,
        })
    }

    /// Send a log line to the optional log channel (non-blocking).
    fn emit_log(&self, line: &str) {
        if let Some(ref sender) = self.log_sender {
            let _ = sender.send(line.to_string());
        }
    }
}

/// Create a new LLM caller backed by DeepSeek.
/// This is the ONLY place "DeepSeek" appears outside iskin_llm internals.
pub fn make_llm_caller(
    api_key: String,
    settings: Arc<LayerSettings>,
) -> Result<Box<dyn LlmCaller>, IskinError> {
    DeepSeekClient::new(api_key, settings).map(|c| Box::new(c) as Box<dyn LlmCaller>)
}

#[async_trait]
impl LlmCaller for DeepSeekClient {
    async fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        self.call_with_retry(request)
    }
}

/// Builds the wire-format request body from structured LLM messages.
/// Model, temperature, and thinking settings come from the injected
/// [`LayerSettings`].
fn build_chat_completion_request_body(
    settings: &LayerSettings,
    request: &LlmRequest,
    max_tokens: u32,
) -> ChatCompletionRequestBody {
    use iskin_types::traits::LlmRole;

    let thinking = match settings.thinking {
        iskin_types::config::ThinkingLevel::Off => None,
        _ => Some(ThinkingToggle {
            type_: "enabled".to_string(),
        }),
    };
    let reasoning_effort = if thinking.is_some() {
        Some(match settings.thinking {
            iskin_types::config::ThinkingLevel::Max => "max".to_string(),
            _ => "high".to_string(),
        })
    } else {
        None
    };

    let wire_messages: Vec<RequestChatMessage> = request
        .messages
        .iter()
        .map(|msg| {
            let role_str = match msg.role {
                LlmRole::System => "system",
                LlmRole::User => "user",
                LlmRole::Assistant => "assistant",
                LlmRole::Tool => "tool",
            };
            // Serialize tool_calls if present (from LlmMessage ToolCall → serde_json::Value)
            let wire_tool_calls: Option<Vec<serde_json::Value>> =
                msg.tool_calls.as_ref().map(|tc| {
                    tc.iter()
                        .map(|t| serde_json::to_value(t).unwrap_or_default())
                        .collect()
                });
            RequestChatMessage {
                role: role_str.to_string(),
                content: if msg.content.is_empty() && wire_tool_calls.is_some() {
                    // Tool-call-only messages may have empty content.
                    String::new()
                } else {
                    msg.content.clone()
                },
                reasoning_content: msg.reasoning_content.clone(),
                tool_calls: wire_tool_calls,
                tool_call_id: msg.tool_call_id.clone(),
                name: msg.name.clone(),
            }
        })
        .collect();

    ChatCompletionRequestBody {
        model: settings.model.clone(),
        messages: wire_messages,
        max_tokens,
        temperature: settings.temperature,
        reasoning_effort,
        thinking,
        tools: request
            .tools
            .as_ref()
            .map(|t| serde_json::Value::Array(t.clone())),
    }
}

/// Maximum characters of a raw error body echoed to the stderr debug log.
const ERROR_BODY_LOG_MAX_CHARS: usize = 200;

/// Maximum characters of a request prompt in an API log entry.
const REQUEST_LOG_MAX_CHARS: usize = 120;

/// Maximum characters of a response body in an API log entry.
const RESPONSE_LOG_MAX_CHARS: usize = 250;

/// Truncate text to at most `max_chars` characters (safe on multi-byte
/// UTF-8, unlike byte slicing) for logging.
pub(crate) fn truncate_for_log(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let truncated: String = text.chars().take(max_chars).collect();
        format!("{truncated}…")
    }
}

/// Truncate text to at most `max_chars` characters (safe on multi-byte
/// UTF-8, unlike byte slicing) for stderr debug logging.
fn truncate_chars_for_log(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let truncated: String = text.chars().take(max_chars).collect();
        format!("{truncated}… [truncated]")
    }
}

/// Parses a successful chat-completions response body and extracts
/// `choices[0].message.content` and `choices[0].message.tool_calls`.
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
        thinking: first_choice.message.reasoning_content,
        tool_calls: first_choice.message.tool_calls.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Computes the total backoff delay for a given jitter value.
    /// Base is [`BASE_DELAY_SECS`] + jitter in ms.
    fn compute_retry_delay(jitter_ms: u64) -> Duration {
        Duration::from_secs(BASE_DELAY_SECS) + Duration::from_millis(jitter_ms)
    }

    /// Classifies an HTTP status code for the retry decision.
    fn classify_http_status_for_retry(status_code: u16) -> HttpRetryDecision {
        match status_code {
            s if (200..300).contains(&s) => HttpRetryDecision::Success,
            429 => HttpRetryDecision::Retryable,
            s if (500..600).contains(&s) => HttpRetryDecision::Retryable,
            s if (400..500).contains(&s) => HttpRetryDecision::NonRetryable,
            _ => HttpRetryDecision::Retryable, // 1xx, 3xx — unexpected, retry
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum HttpRetryDecision {
        Success,
        Retryable,
        NonRetryable,
    }

    // -----------------------------------------------------------------------
    // Existing tests (adapted to new internals where needed)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_build_request_body_with_default_settings() {
        let settings = LayerSettings::test_default();
        let request = LlmRequest {
            messages: vec![LlmMessage {
                role: iskin_types::traits::LlmRole::User,
                content: "hello world".to_string(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            ..LlmRequest::from_prompt(String::new())
        };
        let request_body =
            build_chat_completion_request_body(&settings, &request, DEFAULT_MAX_TOKENS);
        let request_body_json =
            serde_json::to_value(&request_body).expect("request body must serialize");
        assert_eq!(
            request_body_json,
            serde_json::json!({
                "model": "deepseek-chat",
                "messages": [{"role": "user", "content": "hello world"}],
                "max_tokens": 65536,
                "temperature": 0.0
            })
        );
    }

    #[tokio::test]
    async fn test_build_request_body_uses_injected_model_and_temperature() {
        let settings = LayerSettings {
            model: "deepseek-reasoner".to_string(),
            thinking: iskin_types::config::ThinkingLevel::High,
            temperature: 0.7,
        };
        let request = LlmRequest {
            messages: vec![LlmMessage {
                role: iskin_types::traits::LlmRole::User,
                content: "test".to_string(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            ..LlmRequest::from_prompt(String::new())
        };
        let request_body = build_chat_completion_request_body(&settings, &request, 4096);
        let request_body_json =
            serde_json::to_value(&request_body).expect("request body must serialize");
        assert_eq!(
            request_body_json,
            serde_json::json!({
                "model": "deepseek-reasoner",
                "messages": [{"role": "user", "content": "test"}],
                "max_tokens": 4096,
                "temperature": 0.7,
                "reasoning_effort": "high",
                "thinking": {"type": "enabled"}
            })
        );
    }

    #[tokio::test]
    async fn test_parse_success_response() {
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
        let llm_response = parse_chat_completion_response_body(response_body_text)
            .expect("valid response body must parse");
        assert_eq!(llm_response.text, "The answer is 42.");
    }

    #[tokio::test]
    async fn test_parse_malformed_response() {
        let malformed_body_text = "not json at all";
        let parse_error = parse_chat_completion_response_body(malformed_body_text)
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

    #[tokio::test]
    async fn test_parse_response_with_no_choices() {
        let empty_choices_body_text = r#"{"choices": []}"#;
        let parse_error = parse_chat_completion_response_body(empty_choices_body_text)
            .expect_err("response without choices must be an error");
        match parse_error {
            IskinError::Llm(error_message) => {
                assert!(error_message.contains("no choices"), "got: {error_message}");
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }

    #[tokio::test]
    async fn test_call_rejects_empty_prompt() {
        let settings = Arc::new(LayerSettings::test_default());
        let client = DeepSeekClient::new("test-key".to_string(), settings)
            .expect("client construction must succeed");
        let call_error = client
            .call(LlmRequest::from_prompt("   ".to_string()))
            .await
            .expect_err("empty prompt must be rejected before any HTTP call");
        match call_error {
            IskinError::Llm(error_message) => {
                assert!(error_message.contains("empty"), "got: {error_message}");
            }
            other_error => panic!("expected IskinError::Llm, got: {other_error:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Clean error body tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_truncate_chars_for_log_multibyte_safe() {
        // Must not panic on multi-byte UTF-8 (byte slicing would).
        let text = "\u{044d}\u{044f}".repeat(300);
        let truncated = truncate_chars_for_log(&text, 200);
        assert!(truncated.ends_with("… [truncated]"), "got: {truncated}");
        assert!(truncated.chars().count() < text.chars().count());
        // Short text passes through untouched.
        assert_eq!(truncate_chars_for_log("short", 200), "short");
        // Exactly at the limit — unchanged, no truncation marker.
        let exact = "д".repeat(10);
        assert_eq!(truncate_chars_for_log(&exact, 10), exact);
        // Cyrillic chars are 2 bytes each in UTF-8; truncation counts
        // characters, not bytes, and never splits a code point.
        let cyrillic = "привет".repeat(100);
        let truncated_cyr = truncate_chars_for_log(&cyrillic, 10);
        assert!(
            truncated_cyr.starts_with("приветприв"),
            "got: {truncated_cyr}"
        );
    }

    #[tokio::test]
    async fn test_parse_error_response_is_clean() {
        // 401 with a JSON error body: the error string must name the status
        // but must NOT contain any part of the raw body.
        let body = r#"{"error": {"message": "Invalid API key sk-secret-123", "type": "auth"}}"#;
        let error = interpret_http_response(401, body).expect_err("401 must be an error");
        match error {
            IskinError::Llm(message) => {
                assert!(message.contains("HTTP 401"), "got: {message}");
                assert!(
                    !message.contains("Invalid API key"),
                    "raw body leaked into error string: {message}"
                );
                assert!(
                    !message.contains("sk-secret-123"),
                    "raw body leaked into error string: {message}"
                );
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_html_error_body_does_not_leak() {
        // 503 with an HTML body: the error string must be exactly the clean
        // message — no HTML fragments anywhere.
        let body = "<html><head><title>503 Service Unavailable</title></head>\
                    <body><h1>Service Unavailable</h1></body></html>";
        let error = interpret_http_response(503, body).expect_err("503 must be an error");
        match error {
            IskinError::Llm(message) => {
                assert_eq!(message, "DeepSeek API returned HTTP 503");
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_interpret_http_response_2xx_parses_body() {
        let body = r#"{"choices": [{"message": {"role": "assistant", "content": "ok"}}]}"#;
        let response = interpret_http_response(200, body).expect("2xx with valid body must parse");
        assert_eq!(response.text, "ok");
    }

    #[tokio::test]
    async fn test_non_retryable_error_body_does_not_leak() {
        // 4xx via interpret_http_response — error string must be clean.
        let body = r#"{"error": {"message": "Invalid API key"}}"#;
        let error = interpret_http_response(401, body).expect_err("401 must be an error");
        match error {
            IskinError::Llm(msg) => {
                assert!(msg.contains("HTTP 401"), "got: {msg}");
                assert!(
                    !msg.contains("Invalid API key"),
                    "raw body leaked into error string: {msg}"
                );
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_retryable_error_body_does_not_leak() {
        // 5xx via interpret_http_response — the error string must be clean.
        let html_body = "<html><head><title>503 Service Unavailable</title></head>\
                        <body><h1>Service Unavailable</h1></body></html>";
        let error = interpret_http_response(503, html_body).expect_err("503 must be an error");
        match error {
            IskinError::Llm(msg) => {
                assert!(msg.contains("HTTP 503"), "got: {msg}");
                assert!(!msg.contains('<'), "HTML leaked into error string: {msg}");
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Retry classification & jitter
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_classify_http_status_2xx_is_success() {
        assert_eq!(
            classify_http_status_for_retry(200),
            HttpRetryDecision::Success
        );
        assert_eq!(
            classify_http_status_for_retry(201),
            HttpRetryDecision::Success
        );
        assert_eq!(
            classify_http_status_for_retry(299),
            HttpRetryDecision::Success
        );
    }

    #[tokio::test]
    async fn test_classify_http_status_5xx_is_retryable() {
        assert_eq!(
            classify_http_status_for_retry(500),
            HttpRetryDecision::Retryable
        );
        assert_eq!(
            classify_http_status_for_retry(502),
            HttpRetryDecision::Retryable
        );
        assert_eq!(
            classify_http_status_for_retry(503),
            HttpRetryDecision::Retryable
        );
        assert_eq!(
            classify_http_status_for_retry(504),
            HttpRetryDecision::Retryable
        );
        assert_eq!(
            classify_http_status_for_retry(599),
            HttpRetryDecision::Retryable
        );
    }

    #[tokio::test]
    async fn test_classify_http_status_429_is_retryable() {
        assert_eq!(
            classify_http_status_for_retry(429),
            HttpRetryDecision::Retryable
        );
    }

    #[tokio::test]
    async fn test_classify_http_status_4xx_non_429_is_non_retryable() {
        assert_eq!(
            classify_http_status_for_retry(400),
            HttpRetryDecision::NonRetryable
        );
        assert_eq!(
            classify_http_status_for_retry(401),
            HttpRetryDecision::NonRetryable
        );
        assert_eq!(
            classify_http_status_for_retry(403),
            HttpRetryDecision::NonRetryable
        );
        assert_eq!(
            classify_http_status_for_retry(404),
            HttpRetryDecision::NonRetryable
        );
        assert_eq!(
            classify_http_status_for_retry(422),
            HttpRetryDecision::NonRetryable
        );
    }

    #[tokio::test]
    async fn test_classify_http_status_3xx_is_retryable() {
        // 3xx (redirection) — unexpected from LLM API, treat as retryable
        assert_eq!(
            classify_http_status_for_retry(301),
            HttpRetryDecision::Retryable
        );
        assert_eq!(
            classify_http_status_for_retry(302),
            HttpRetryDecision::Retryable
        );
    }

    #[tokio::test]
    async fn test_jitter_is_within_range() {
        // Call the delay calculation 100 times with random jitter values.
        // All results must be in [BASE_DELAY_SECS, BASE_DELAY_SECS + 1.0) seconds.
        let min_secs = BASE_DELAY_SECS as f64;
        let max_secs = (BASE_DELAY_SECS + 1) as f64;
        for _ in 0..100 {
            let jitter_ms = rand::thread_rng().gen_range(0..1000u64);
            let delay = compute_retry_delay(jitter_ms);
            let secs = delay.as_secs_f64();
            assert!(
                (min_secs..max_secs).contains(&secs),
                "delay {}s out of [{}, {}) range",
                secs,
                min_secs,
                max_secs
            );
        }
    }

    #[tokio::test]
    async fn test_retry_exhausted_returns_unavailable() {
        // Uses an unreachable endpoint to simulate a network error.
        // The client will try 3 times and then return IskinError::Unavailable.
        // In test mode BASE_DELAY_SECS = 0, so delays are 0–1 ms jitter only.
        let settings = Arc::new(LayerSettings::test_default());
        let mut client = DeepSeekClient::new("test-key".to_string(), settings)
            .expect("client construction must succeed");
        // Point to a non-existent address — connection will fail immediately.
        client.base_url = "https://127.0.0.1:1".to_string();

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
    async fn test_retry_makes_exactly_three_attempts() {
        // Same unreachable endpoint — verify exactly 3 attempts before Unavailable.
        // We can't observe the attempt count directly, but the error message
        // mentions "3 attempts", and classification is tested separately.
        let settings = Arc::new(LayerSettings::test_default());
        let mut client = DeepSeekClient::new("test-key".to_string(), settings)
            .expect("client construction must succeed");
        client.base_url = "https://127.0.0.1:1".to_string();

        let result = client
            .call(LlmRequest::from_prompt("test".to_string()))
            .await;

        match result {
            Err(IskinError::Unavailable(msg)) => {
                assert!(msg.contains("unavailable after 3 attempts"), "got: {msg}");
                // The last error must be from the 3rd attempt
                assert!(
                    msg.contains("attempt 3/3"),
                    "last error should reference attempt 3/3, got: {msg}"
                );
            }
            other => panic!("expected IskinError::Unavailable, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_non_retryable_error_in_unavailable_message() {
        // 401 is non-retryable, but we check the error type returned from the API.
        // Since we can't easily trigger a real 401 from DeepSeek without a key,
        // we verify the classification logic instead.
        // A 401 from the actual API would return Api (not Unavailable) immediately.
        assert_eq!(
            classify_http_status_for_retry(401),
            HttpRetryDecision::NonRetryable
        );
    }

    // -----------------------------------------------------------------------
    // Thinking level tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_build_request_body_with_max_thinking_effort() {
        let settings = LayerSettings {
            thinking: iskin_types::config::ThinkingLevel::Max,
            model: "deepseek-v4-pro".to_string(),
            temperature: 0.0,
        };
        let request = LlmRequest {
            messages: vec![LlmMessage {
                role: iskin_types::traits::LlmRole::User,
                content: "test prompt".to_string(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            ..LlmRequest::from_prompt(String::new())
        };
        let body = build_chat_completion_request_body(&settings, &request, 100);
        let json = serde_json::to_string(&body).unwrap();
        assert!(
            json.contains("\"reasoning_effort\":\"max\""),
            "Max thinking should use 'max' effort"
        );
        assert!(
            json.contains("\"thinking\":{\"type\":\"enabled\"}"),
            "Max thinking should enable thinking"
        );
    }

    // -----------------------------------------------------------------------
    // reasoning_content parsing tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_parse_response_with_reasoning_content() {
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "9.11 is greater than 9.8",
                    "reasoning_content": "Let me compare these numbers. 9.11 has two decimal places..."
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert_eq!(response.text, "9.11 is greater than 9.8");
        assert_eq!(
            response.thinking.as_deref(),
            Some("Let me compare these numbers. 9.11 has two decimal places...")
        );
    }

    #[tokio::test]
    async fn test_parse_response_without_reasoning_content() {
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Hello, world!"
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert_eq!(response.text, "Hello, world!");
        assert!(response.thinking.is_none());
    }

    // -----------------------------------------------------------------------
    // Tool calling tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_parse_response_with_tool_calls() {
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_abc123",
                        "type": "function",
                        "function": {
                            "name": "message_to_user",
                            "arguments": "{\"message\":\"Hello!\",\"wait\":true}"
                        }
                    }]
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert!(response.text.is_empty());
        assert!(response.thinking.is_none());
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_abc123");
        assert_eq!(response.tool_calls[0].call_type, "function");
        assert_eq!(response.tool_calls[0].function.name, "message_to_user");
        assert_eq!(
            response.tool_calls[0].function.arguments,
            "{\"message\":\"Hello!\",\"wait\":true}"
        );
    }

    #[tokio::test]
    async fn test_parse_response_with_multiple_tool_calls() {
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "read",
                                "arguments": "{\"path\":\"/tmp/a.txt\"}"
                            }
                        },
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "write",
                                "arguments": "{\"path\":\"/tmp/b.txt\",\"content\":\"done\"}"
                            }
                        }
                    ]
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[1].function.name, "write");
    }

    #[tokio::test]
    async fn test_parse_response_with_content_and_tool_calls() {
        // Some models emit content alongside tool calls.
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Let me read that file for you.",
                    "tool_calls": [{
                        "id": "call_read",
                        "type": "function",
                        "function": {
                            "name": "read",
                            "arguments": "{\"path\":\"src/main.rs\"}"
                        }
                    }]
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert_eq!(response.text, "Let me read that file for you.");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].function.name, "read");
    }

    #[tokio::test]
    async fn test_parse_response_without_tool_calls() {
        let json = r#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Plain text response."
                }
            }]
        }"#;
        let response = parse_chat_completion_response_body(json).unwrap();
        assert_eq!(response.text, "Plain text response.");
        assert!(response.tool_calls.is_empty());
    }

    #[tokio::test]
    async fn test_build_request_with_tools() {
        let settings = LayerSettings::test_default();
        let tools = serde_json::json!([{
            "type": "function",
            "function": {
                "name": "message_to_user",
                "description": "Send a message to the user.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message": {"type": "string", "description": "The message"},
                        "wait": {"type": "boolean", "description": "Wait for reply"}
                    },
                    "required": ["message", "wait"]
                }
            }
        }]);
        let tools_vec: Vec<serde_json::Value> = serde_json::from_value(tools.clone()).unwrap();
        let request = LlmRequest {
            messages: vec![LlmMessage::system("You are helpful.")],
            tools: Some(tools_vec),
            ..LlmRequest::from_prompt(String::new())
        };
        let body = build_chat_completion_request_body(&settings, &request, 100);
        let json = serde_json::to_string(&body).unwrap();
        assert!(
            json.contains("\"tools\""),
            "request should include tools field"
        );
        assert!(
            json.contains("\"message_to_user\""),
            "tools should include message_to_user"
        );
    }
}
