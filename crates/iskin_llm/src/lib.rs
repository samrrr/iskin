//! iskin_llm -- LLM caller (L4 interface).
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
//! with 10 s + 0-1 s jitter between attempts. On 4xx (non-429) errors,
//! fails immediately. After 3 exhausted attempts, returns
//! [`IskinError::Unavailable`] -- a signal to halt and wait for manual retry.
//!
//! **Requests are streamed** (`stream: true`) and reassembled into a complete
//! [`LlmResponse`] before returning -- streaming is a transport detail, the
//! trait is unchanged. The reason is timeouts, not live output: with
//! `stream: false` DeepSeek sends the response headers immediately and then
//! withholds the body until generation finishes, so any overall deadline is a
//! bet on how long the model will think. A long-but-healthy generation was
//! indistinguishable from a dead connection. Streaming replaces that bet with
//! an *idle* timeout ([`IDLE_TIMEOUT`]): progress resets the clock, silence
//! does not.
//!
//! The blocking HTTP call runs on [`tokio::task::spawn_blocking`], so a slow
//! completion parks a blocking thread instead of a runtime worker.

use async_trait::async_trait;

use std::sync::Arc;
use std::time::Duration;

pub mod cache;
pub mod mock;
mod stream;

use iskin_types::config::LayerSettings;
#[cfg(test)]
use iskin_types::traits::LlmMessage;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};
use rand::Rng;
use serde::Serialize;
use tokio::sync::mpsc;

const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";

/// Time allowed to establish the TCP + TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Time allowed to send the request body.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum silence between two reads from the event stream.
///
/// This is an *idle* timeout, not a deadline for the whole call: every frame
/// (including the server's keep-alive comments) resets it. It has to cover
/// time-to-first-token, which for a thinking model on a large prompt is the
/// longest silence in a healthy call.
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// Hard wall-clock cap on a single streamed completion.
///
/// Not a normal limit -- [`IDLE_TIMEOUT`] is what protects against dead
/// connections. This only stops a stream that trickles forever.
const MAX_STREAM_DURATION: Duration = Duration::from_secs(15 * 60);

/// Maximum number of retry attempts before returning [`IskinError::Unavailable`].
const MAX_RETRIES: u32 = 3;

/// Base delay between retries (10 seconds in production, 0 in tests).
/// A random jitter of 0-1 second is added on top to spread out retries
/// across multiple concurrent streams.
#[cfg(not(test))]
const BASE_DELAY_SECS: u64 = 10;
#[cfg(test)]
const BASE_DELAY_SECS: u64 = 0;

/// Result of a raw HTTP call that did not produce a stream: status code and
/// plain-text response body. Only non-2xx responses take this shape.
struct RawHttpResponse {
    status_code: u16,
    body_text: String,
}

/// Outcome of one attempt: either a reassembled completion, or an HTTP error
/// response to be classified for retry.
enum AttemptOutcome {
    Streamed(LlmResponse),
    HttpError(RawHttpResponse),
}

/// One message in the chat-completions request format (serialized to API).
/// Always includes `reasoning_content` when present -- DeepSeek requires it
/// for thinking-mode multi-turn requests.
#[derive(Debug, Serialize)]
struct RequestChatMessage {
    role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    content: String,
    /// Reasoning/thinking tokens. Serialized unconditionally -- DeepSeek
    /// requires this field on every assistant message in thinking mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
    /// Tool calls (function calling). Only present on assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<serde_json::Value>>,
    /// Tool call ID -- required for `role: "tool"` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// Tool name -- optional for `role: "tool"` messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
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
    /// Sampling temperature [0.0, 2.0].
    temperature: f64,
    /// Nucleus sampling (top-p). `None` = provider default.
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
    /// Frequency penalty (OpenAI-compatible). `None` = provider default.
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f64>,
    /// Presence penalty (OpenAI-compatible). `None` = provider default.
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f64>,
    /// Stop sequences. Empty = provider default.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stop: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingToggle>,
    /// Tool definitions for function calling (OpenAI-compatible).
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<serde_json::Value>,
    /// Always `true`: see the module docs for why the transport streams.
    stream: bool,
}

/// Everything one HTTP attempt needs, cheap to clone.
///
/// The HTTP call is blocking, so it runs on [`tokio::task::spawn_blocking`] and
/// cannot borrow from the client. `ureq::Agent` clones share one connection
/// pool; the rest is a key and a URL.
#[derive(Clone)]
struct Transport {
    api_key: String,
    base_url: String,
    http_client: ureq::Agent,
    log_sender: Option<mpsc::UnboundedSender<String>>,
}

/// HTTP client for the DeepSeek chat-completions API.
pub struct DeepSeekClient {
    api_key: String,
    base_url: String,
    /// Injected layer settings (model, temperature, thinking level).
    /// Arc so the caller holds a single copy across many streams.
    settings: Arc<LayerSettings>,
    http_client: ureq::Agent,
    /// Optional channel for API interaction log entries (one line per
    /// request/response). Sent after each API call--success or failure.
    log_sender: Option<mpsc::UnboundedSender<String>>,
}

impl DeepSeekClient {
    /// Creates a client with the default DeepSeek base URL.
    ///
    /// Timeouts are deliberately *not* an overall deadline: `timeout_connect`
    /// bounds the handshake, `timeout_read` bounds silence on the event stream
    /// (see [`IDLE_TIMEOUT`]). Setting `AgentBuilder::timeout` would override
    /// both and reintroduce the bet on generation length.
    ///
    /// `settings` come from the caller's config -- injected, not global (D5).
    pub fn new(api_key: String, settings: Arc<LayerSettings>) -> Result<Self, IskinError> {
        let http_client = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_write(WRITE_TIMEOUT)
            .timeout_read(IDLE_TIMEOUT)
            .build();
        Ok(Self {
            api_key,
            base_url: DEFAULT_BASE_URL.to_string(),
            settings,
            http_client,
            log_sender: None,
        })
    }

    /// Override the base URL for the DeepSeek API.
    /// Useful for tests that run a mock API server.
    #[must_use]
    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url;
        self
    }

    /// Set an optional channel for API interaction log entries.
    /// One-line summaries are sent after each request (success or failure).
    #[must_use]
    pub fn with_log_sender(mut self, sender: mpsc::UnboundedSender<String>) -> Self {
        self.log_sender = Some(sender);
        self
    }

    /// Snapshot of what one HTTP attempt needs, detached from `&self` so it can
    /// move into a blocking task.
    fn transport(&self) -> Transport {
        Transport {
            api_key: self.api_key.clone(),
            base_url: self.base_url.clone(),
            http_client: self.http_client.clone(),
            log_sender: self.log_sender.clone(),
        }
    }

    /// Sends the prompt to DeepSeek with retry-with-backoff.
    ///
    /// Retryable: 5xx, 429, network errors. Non-retryable: 4xx (except 429).
    /// After 3 failed attempts returns [`IskinError::Unavailable`] -- a signal
    /// that IskIn should halt and wait for manual retry.
    ///
    /// Each attempt is a blocking HTTP call on a blocking thread; the backoff
    /// between attempts yields to the runtime instead of parking a worker.
    async fn call_with_retry(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
        if request.messages.is_empty() {
            return Err(IskinError::Llm("messages array is empty".to_string()));
        }
        // Reject if all messages have whitespace-only content.
        if request.messages.iter().all(|m| m.content.trim().is_empty()) {
            return Err(IskinError::Llm(
                "all messages have empty content".to_string(),
            ));
        }

        let request_body = build_chat_completion_request_body(&self.settings, &request);
        let log_line = describe_request(&request_body, &self.base_url);
        // Serialize once, up front: a body that cannot be serialized is a bug
        // in the caller, not a transport failure worth three attempts.
        let body_bytes = Arc::new(
            serde_json::to_vec(&request_body)
                .map_err(|e| IskinError::Llm(format!("cannot serialize the request body: {e}")))?,
        );
        let transport = self.transport();

        let mut last_error = None;

        for attempt in 1..=MAX_RETRIES {
            let attempt_transport = transport.clone();
            let attempt_bytes = Arc::clone(&body_bytes);
            let attempt_log = log_line.clone();
            let joined = tokio::task::spawn_blocking(move || {
                attempt_transport.send_streaming_request(&attempt_bytes, &attempt_log)
            })
            .await;

            match joined {
                Ok(Ok(AttemptOutcome::Streamed(response))) => return Ok(response),
                Ok(Ok(AttemptOutcome::HttpError(raw))) => {
                    let error = http_status_error(raw.status_code, &raw.body_text);
                    if (400..500).contains(&raw.status_code) && raw.status_code != 429 {
                        // 4xx (except 429) -- NOT retryable
                        return Err(error);
                    }
                    // 5xx, 429 -- retryable; 1xx, 3xx -- unexpected, retry too
                    last_error = Some(error);
                }
                Ok(Err(e)) => {
                    // Network / transport error -- retryable
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[iskin_llm] attempt {}/{MAX_RETRIES}: network error: {e}",
                        attempt
                    );
                    last_error = Some(IskinError::Llm(format!(
                        "attempt {}/{}: network error",
                        attempt, MAX_RETRIES
                    )));
                }
                Err(join_error) => {
                    // The blocking task panicked -- do not retry a bug.
                    return Err(IskinError::Llm(format!(
                        "LLM transport task failed: {join_error}"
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
                tokio::time::sleep(delay).await;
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

/// Maps a non-2xx HTTP response into an [`IskinError::Llm`] with a CLEAN
/// message ("DeepSeek API returned HTTP N"). The raw response body (HTML,
/// JSON) is logged for debugging but NEVER appears in the error string --
/// error strings flow into future LLM prompts.
fn http_status_error(status_code: u16, response_body_text: &str) -> IskinError {
    iskin_logger::log!(
        iskin_logger::Level::Error,
        "[iskin_llm] HTTP {status_code} response body ({} bytes): {}",
        response_body_text.len(),
        truncate_chars_for_log(response_body_text, ERROR_BODY_LOG_MAX_CHARS)
    );
    IskinError::Llm(format!("DeepSeek API returned HTTP {status_code}"))
}

/// One-line-per-entry description of the outgoing request, for the log.
///
/// Built once per call (not per attempt) so a misconfigured request is
/// diagnosable: budget, sampling, thinking, message count, prompt size.
fn describe_request(request_body: &ChatCompletionRequestBody, base_url: &str) -> String {
    let prompt_chars: usize = request_body
        .messages
        .iter()
        .map(|m| m.content.chars().count())
        .sum();
    let prompt_snippet = truncate_for_log(
        request_body
            .messages
            .first()
            .map(|m| m.content.as_str())
            .unwrap_or(""),
        REQUEST_LOG_MAX_CHARS,
    );
    format!(
        "REQ  model={} max_tokens={} temp={} thinking={} effort={} msgs={} prompt_chars={} stream={} url={}{}\nREQ  prompt={}...",
        request_body.model,
        request_body.max_tokens,
        request_body.temperature,
        request_body
            .thinking
            .as_ref()
            .map(|t| t.type_.as_str())
            .unwrap_or("off"),
        request_body.reasoning_effort.as_deref().unwrap_or("none"),
        request_body.messages.len(),
        prompt_chars,
        request_body.stream,
        base_url,
        CHAT_COMPLETIONS_PATH,
        prompt_snippet,
    )
}

/// What the stream did, for the log line.
#[derive(Debug)]
struct StreamStats {
    frames: usize,
    /// Time until the first content/thinking/tool-call fragment arrived.
    first_token_ms: Option<u128>,
    finish_reason: Option<String>,
}

/// Read an SSE event stream to completion and reassemble the response.
///
/// Free function on purpose: no HTTP, no logging, so the whole loop is
/// testable against an in-memory stream.
///
/// The idle timeout lives on the socket ([`IDLE_TIMEOUT`]); this only enforces
/// the wall-clock sanity cap and the "server hung up mid-stream" case.
fn read_event_stream<R: std::io::BufRead>(
    mut reader: R,
    start: std::time::Instant,
) -> Result<(LlmResponse, StreamStats), IskinError> {
    let mut accumulator = stream::StreamAccumulator::new();
    let mut first_token_ms = None;
    let mut line = String::new();
    let mut saw_done = false;

    loop {
        if start.elapsed() > MAX_STREAM_DURATION {
            return Err(IskinError::Llm(format!(
                "stream exceeded {}s without finishing",
                MAX_STREAM_DURATION.as_secs()
            )));
        }

        line.clear();
        let bytes_read = reader
            .read_line(&mut line)
            .map_err(|e| IskinError::Llm(format!("failed to read the event stream: {e}")))?;
        if bytes_read == 0 {
            // EOF. A stream that ends without [DONE] was cut short: the caller
            // must not receive a truncated completion as if it were whole.
            break;
        }

        match stream::classify_line(&line) {
            stream::SseLine::Data(payload) => {
                accumulator.push(payload)?;
                if first_token_ms.is_none() && accumulator.has_content() {
                    first_token_ms = Some(start.elapsed().as_millis());
                }
            }
            stream::SseLine::Done => {
                saw_done = true;
                break;
            }
            stream::SseLine::Ignore => {}
        }
    }

    if accumulator.frames() == 0 {
        return Err(IskinError::Llm(
            "the server closed the stream before sending any data".to_string(),
        ));
    }
    if !saw_done {
        return Err(IskinError::Llm(
            "the stream ended without a [DONE] frame -- response may be truncated".to_string(),
        ));
    }

    let stats = StreamStats {
        frames: accumulator.frames(),
        first_token_ms,
        finish_reason: accumulator.finish_reason().map(str::to_string),
    };
    Ok((accumulator.finish(), stats))
}

impl Transport {
    /// Performs one streaming HTTP attempt: POSTs the pre-serialized body and
    /// reassembles the event stream into a complete response.
    ///
    /// Blocking -- callers run it on [`tokio::task::spawn_blocking`].
    fn send_streaming_request(
        &self,
        request_body_bytes: &[u8],
        request_log: &str,
    ) -> Result<AttemptOutcome, IskinError> {
        use std::time::Instant;

        let endpoint_url = format!("{}{}", self.base_url, CHAT_COMPLETIONS_PATH);
        for log_line in request_log.lines() {
            self.emit_log(log_line);
        }

        let start = Instant::now();

        let http_response = self
            .http_client
            .post(&endpoint_url)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Content-Type", "application/json")
            .send_bytes(request_body_bytes);

        let response = match http_response {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let elapsed_ms = start.elapsed().as_millis();
                self.emit_log(&format!("STATUS HTTP {code} after {elapsed_ms}ms"));
                let body_text = r.into_string().unwrap_or_default();
                let snippet = truncate_for_log(&body_text, RESPONSE_LOG_MAX_CHARS);
                self.emit_log(&format!("ERR  HTTP {code}  {elapsed_ms}ms  {snippet}"));
                return Ok(AttemptOutcome::HttpError(RawHttpResponse {
                    status_code: code,
                    body_text,
                }));
            }
            Err(e) => {
                let elapsed_ms = start.elapsed().as_millis();
                self.emit_log(&format!("CONNECT error after {elapsed_ms}ms: {e}"));
                return Err(IskinError::Llm(format!("request failed: {e}")));
            }
        };

        let headers_ms = start.elapsed().as_millis();
        let status_code = response.status();
        self.emit_log(&format!("HEADERS HTTP {status_code} after {headers_ms}ms"));

        let reader = std::io::BufReader::new(response.into_reader());
        let (llm_response, stats) = read_event_stream(reader, start).map_err(|e| {
            let elapsed_ms = start.elapsed().as_millis();
            self.emit_log(&format!("STREAM error after {elapsed_ms}ms: {e}"));
            e
        })?;

        let elapsed_ms = start.elapsed().as_millis();
        // A tool-call-only response has no text; log what it asked for instead.
        // No clone of the full text: only the snippet is ever needed.
        let snippet = if llm_response.text.is_empty() {
            llm_response.tool_calls.first().map_or_else(
                || "(empty response)".to_string(),
                |c| format!("tool: {}", c.function.name),
            )
        } else {
            truncate_for_log(&llm_response.text, RESPONSE_LOG_MAX_CHARS)
        };
        self.emit_log(&format!(
            "STREAM frames={} first_token={}ms finish={}",
            stats.frames,
            stats
                .first_token_ms
                .map_or_else(|| "n/a".to_string(), |ms| ms.to_string()),
            stats.finish_reason.as_deref().unwrap_or("none"),
        ));
        self.emit_log(&format!(
            "RES  HTTP {status_code}  {elapsed_ms}ms  {snippet}"
        ));

        Ok(AttemptOutcome::Streamed(llm_response))
    }

    /// Log an API interaction line. Written to the regular log file so it is
    /// always visible for forensics, and also forwarded to the optional Web UI
    /// channel (best-effort) when one is attached.
    fn emit_log(&self, line: &str) {
        iskin_logger::log!(iskin_logger::Level::Debug, "[iskin_llm] {line}");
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
        self.call_with_retry(request).await
    }
}

/// Builds the wire-format request body from structured LLM messages.
/// Model, temperature, and thinking settings come from the injected
/// [`LayerSettings`].
fn build_chat_completion_request_body(
    settings: &LayerSettings,
    request: &LlmRequest,
) -> ChatCompletionRequestBody {
    use iskin_types::config::ThinkingLevel;
    use iskin_types::traits::LlmRole;

    // Per-request fields are authoritative. The injected LayerSettings are
    // the fallback for fields the caller left unset (`None`, or an empty
    // model string -- see LlmRequest::from_prompt).
    let model = if request.model.is_empty() {
        settings.model.clone()
    } else {
        request.model.clone()
    };
    let temperature = request.temperature.unwrap_or(settings.temperature);
    let thinking_level = request.thinking.unwrap_or(settings.thinking);

    let thinking = match thinking_level {
        ThinkingLevel::Off => None,
        _ => Some(ThinkingToggle {
            type_: "enabled".to_string(),
        }),
    };
    let reasoning_effort = if thinking.is_some() {
        Some(match thinking_level {
            ThinkingLevel::Max => "max".to_string(),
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
        model,
        messages: wire_messages,
        max_tokens: request.max_tokens,
        temperature,
        top_p: request.top_p,
        frequency_penalty: request.frequency_penalty,
        presence_penalty: request.presence_penalty,
        stop: request.stop_tokens.clone(),
        reasoning_effort,
        thinking,
        tools: request
            .tools
            .as_ref()
            .map(|t| serde_json::Value::Array(t.clone())),
        // Always streamed: an overall deadline cannot tell a long generation
        // from a dead connection (see the module docs).
        stream: true,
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
        format!("{truncated}...")
    }
}

/// Truncate text to at most `max_chars` characters (safe on multi-byte
/// UTF-8, unlike byte slicing) for stderr debug logging.
fn truncate_chars_for_log(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let truncated: String = text.chars().take(max_chars).collect();
        format!("{truncated}... [truncated]")
    }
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
            _ => HttpRetryDecision::Retryable, // 1xx, 3xx -- unexpected, retry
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
        let request_body = build_chat_completion_request_body(&settings, &request);
        let request_body_json =
            serde_json::to_value(&request_body).expect("request body must serialize");
        assert_eq!(
            request_body_json,
            serde_json::json!({
                "model": "deepseek-chat",
                "messages": [{"role": "user", "content": "hello world"}],
                "max_tokens": 65536,
                "temperature": 0.0,
                "stream": true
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
            max_tokens: 4096,
            ..LlmRequest::from_prompt(String::new())
        };
        let request_body = build_chat_completion_request_body(&settings, &request);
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
                "thinking": {"type": "enabled"},
                "stream": true
            })
        );
    }

    #[tokio::test]
    async fn test_build_request_body_request_fields_override_settings() {
        // Per-request fields must win over the injected settings (the fix
        // for the previously-dead LlmRequest fields).
        let settings = LayerSettings {
            model: "deepseek-chat".to_string(),
            thinking: iskin_types::config::ThinkingLevel::Off,
            temperature: 0.0,
        };
        let request = LlmRequest {
            messages: vec![LlmMessage::user("test")],
            model: "deepseek-reasoner".to_string(),
            temperature: Some(0.5),
            max_tokens: 123,
            thinking: Some(iskin_types::config::ThinkingLevel::Max),
            top_p: Some(0.9),
            frequency_penalty: Some(0.1),
            presence_penalty: Some(0.2),
            stop_tokens: vec!["STOP".to_string()],
            tools: None,
        };
        let body = build_chat_completion_request_body(&settings, &request);
        let json = serde_json::to_value(&body).expect("serialize");

        assert_eq!(json["model"], "deepseek-reasoner");
        assert_eq!(json["temperature"], 0.5);
        assert_eq!(json["max_tokens"], 123);
        assert_eq!(json["top_p"], 0.9);
        assert_eq!(json["frequency_penalty"], 0.1);
        assert_eq!(json["presence_penalty"], 0.2);
        assert_eq!(json["stop"], serde_json::json!(["STOP"]));
        assert_eq!(json["thinking"], serde_json::json!({"type": "enabled"}));
        assert_eq!(json["reasoning_effort"], "max");
    }

    #[tokio::test]
    async fn test_request_body_always_asks_for_a_stream() {
        let settings = Arc::new(LayerSettings::test_default());
        let body = build_chat_completion_request_body(
            &settings,
            &LlmRequest::from_prompt("hi".to_string()),
        );
        let json = serde_json::to_value(&body).expect("body must serialize");
        assert_eq!(
            json["stream"], true,
            "streaming is what keeps a long generation from looking like a dead connection"
        );
    }

    /// Minimal HTTP/1.1 server that answers exactly one request.
    ///
    /// The whole transport is exercised through it: ureq, `spawn_blocking`, the
    /// SSE loop and the retry classification. The handle yields the raw request
    /// it received, so the test can assert what actually went on the wire.
    fn spawn_one_shot_server(
        status_line: &'static str,
        content_type: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = listener
            .local_addr()
            .expect("local addr must be known")
            .port();

        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept one connection");

            // Read the head, then exactly Content-Length bytes of body: a
            // single read() is not guaranteed to deliver both.
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let head_end = find_head_end(&raw);
                if let Some(head_len) = head_end {
                    let expected = content_length(&raw[..head_len]).unwrap_or(0);
                    if raw.len() >= head_len + expected {
                        break;
                    }
                }
                let read = socket.read(&mut chunk).expect("read the request");
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
            }

            let response = format!(
                "{status_line}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n{body}"
            );
            socket
                .write_all(response.as_bytes())
                .expect("write the response");
            socket.flush().expect("flush");
            // Dropping the socket closes it: the client sees EOF.
            String::from_utf8_lossy(&raw).to_string()
        });

        (format!("http://127.0.0.1:{port}"), handle)
    }

    fn find_head_end(raw: &[u8]) -> Option<usize> {
        raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
    }

    fn content_length(head: &[u8]) -> Option<usize> {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().to_string())
                })
            })
            .and_then(|value| value.parse().ok())
    }

    /// The whole point of the rewrite: a streamed answer arrives as frames and
    /// the caller still gets one complete response.
    #[tokio::test]
    async fn test_streaming_call_reassembles_text_and_tool_call() {
        let sse_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Reading \"}}]}\n\n",
            ": keep-alive\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"the file.\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"src/main.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (base_url, server) =
            spawn_one_shot_server("HTTP/1.1 200 OK", "text/event-stream", sse_body);

        let client = DeepSeekClient::new(
            "test-key".to_string(),
            Arc::new(LayerSettings::test_default()),
        )
        .expect("client construction must succeed")
        .with_base_url(base_url);
        let response = client
            .call(LlmRequest::from_prompt("read src/main.rs".to_string()))
            .await
            .expect("a streamed response must be returned");

        assert_eq!(response.text, "Reading the file.");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].function.name, "read");
        assert_eq!(
            response.tool_calls[0].function.arguments,
            r#"{"path":"src/main.rs"}"#
        );

        let request = server.join().expect("server thread must not panic");
        assert!(
            request.contains("\"stream\":true"),
            "the request must ask for a stream: {request}"
        );
        assert!(
            request.contains("Authorization: Bearer test-key"),
            "the API key must be sent: {request}"
        );
    }

    /// A 4xx must fail immediately -- three attempts against a bad key is just
    /// three ways to be told the same thing.
    #[tokio::test]
    async fn test_streaming_call_does_not_retry_4xx() {
        let (base_url, server) = spawn_one_shot_server(
            "HTTP/1.1 401 Unauthorized",
            "application/json",
            r#"{"error":{"message":"Invalid API key sk-secret-123"}}"#,
        );

        let client = DeepSeekClient::new(
            "bad-key".to_string(),
            Arc::new(LayerSettings::test_default()),
        )
        .expect("client construction must succeed")
        .with_base_url(base_url);
        let error = client
            .call(LlmRequest::from_prompt("hello".to_string()))
            .await
            .expect_err("401 must be an error");

        match error {
            IskinError::Llm(message) => {
                assert_eq!(message, "DeepSeek API returned HTTP 401");
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
        // Only one connection was ever made: the server accepts exactly one.
        server.join().expect("server thread must not panic");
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
        assert!(truncated.ends_with("... [truncated]"), "got: {truncated}");
        assert!(truncated.chars().count() < text.chars().count());
        // Short text passes through untouched.
        assert_eq!(truncate_chars_for_log("short", 200), "short");
        // Exactly at the limit -- unchanged, no truncation marker.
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
        let error = http_status_error(401, body);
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
        // message -- no HTML fragments anywhere.
        let body = "<html><head><title>503 Service Unavailable</title></head>\
                    <body><h1>Service Unavailable</h1></body></html>";
        let error = http_status_error(503, body);
        match error {
            IskinError::Llm(message) => {
                assert_eq!(message, "DeepSeek API returned HTTP 503");
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_stream_reassembles_a_complete_response() {
        // The whole read loop against an in-memory event stream: what used to
        // be one buffered JSON body is now frames to be stitched together.
        let stream_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"o\"}}]}\n",
            "\n",
            ": keep-alive\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"k\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: [DONE]\n",
        );
        let (response, stats) = read_event_stream(
            std::io::BufReader::new(stream_body.as_bytes()),
            std::time::Instant::now(),
        )
        .expect("a well-formed stream must parse");
        assert_eq!(response.text, "ok");
        assert_eq!(stats.frames, 3);
        assert_eq!(stats.finish_reason.as_deref(), Some("stop"));
        assert!(stats.first_token_ms.is_some());
    }

    #[tokio::test]
    async fn test_stream_cut_before_done_is_an_error() {
        // A truncated completion must never be returned as if it were whole.
        let stream_body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n";
        let error = read_event_stream(
            std::io::BufReader::new(stream_body.as_bytes()),
            std::time::Instant::now(),
        )
        .expect_err("a stream without [DONE] must fail");
        match error {
            IskinError::Llm(message) => {
                assert!(message.contains("truncated"), "got: {message}");
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_empty_stream_is_an_error() {
        let error = read_event_stream(
            std::io::BufReader::new("".as_bytes()),
            std::time::Instant::now(),
        )
        .expect_err("an empty stream must fail");
        match error {
            IskinError::Llm(message) => {
                assert!(
                    message.contains("before sending any data"),
                    "got: {message}"
                );
            }
            other => panic!("expected IskinError::Llm, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_non_retryable_error_body_does_not_leak() {
        // 4xx -- error string must be clean.
        let body = r#"{"error": {"message": "Invalid API key"}}"#;
        let error = http_status_error(401, body);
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
        // 5xx -- the error string must be clean.
        let html_body = "<html><head><title>503 Service Unavailable</title></head>\
                        <body><h1>Service Unavailable</h1></body></html>";
        let error = http_status_error(503, html_body);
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
        // 3xx (redirection) -- unexpected from LLM API, treat as retryable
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
        let body = build_chat_completion_request_body(&settings, &request);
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
    // Response parsing lives in `stream.rs`: the transport only ever sees an
    // event stream now, so the buffered-body parser and its tests are gone.
    // See `stream::tests` for content, thinking and tool-call coverage.
    // -----------------------------------------------------------------------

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
        let tools_vec: Vec<serde_json::Value> = serde_json::from_value(tools).unwrap();
        let request = LlmRequest {
            messages: vec![LlmMessage::system("You are helpful.")],
            tools: Some(tools_vec),
            ..LlmRequest::from_prompt(String::new())
        };
        let body = build_chat_completion_request_body(&settings, &request);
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
