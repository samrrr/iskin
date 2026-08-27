//! SSE decoding for the streaming chat-completions API.
//!
//! The transport asks DeepSeek for `stream: true` and reassembles the event
//! stream back into a complete [`LlmResponse`]. Streaming is a transport
//! detail: nothing above `iskin_llm` knows or cares (see the module docs in
//! `lib.rs` for why).
//!
//! Wire format (OpenAI-compatible SSE), one frame per line:
//!
//! ```text
//! data: {"choices":[{"delta":{"content":"Hel"}}]}
//! data: {"choices":[{"delta":{"content":"lo"}}]}
//! : keep-alive
//! data: [DONE]
//! ```
//!
//! Tool calls arrive fragmented: `id`/`type`/`name` in the first frame of a
//! call, `arguments` as a stream of string pieces, each frame tagged with the
//! call's `index`. [`StreamAccumulator`] stitches them back together.

use std::collections::BTreeMap;

use iskin_types::traits::{IskinError, LlmResponse};
use iskin_types::{ToolCall, ToolCallFunction};
use serde::Deserialize;

/// SSE data-frame prefix.
const DATA_PREFIX: &str = "data:";

/// Sentinel payload that closes the stream.
const DONE_SENTINEL: &str = "[DONE]";

/// One decoded line of the event stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SseLine<'a> {
    /// A `data:` frame carrying a JSON payload.
    Data(&'a str),
    /// `data: [DONE]` — the stream is complete.
    Done,
    /// Blank line, `: keep-alive` comment, or a field we do not consume
    /// (`event:`, `id:`, `retry:`).
    Ignore,
}

/// Classify one line of the event stream.
pub(crate) fn classify_line(line: &str) -> SseLine<'_> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let Some(raw_payload) = trimmed.strip_prefix(DATA_PREFIX) else {
        // Blank lines separate frames; `:` starts a comment (keep-alive);
        // other SSE fields are not used by the chat-completions API.
        return SseLine::Ignore;
    };
    let payload = raw_payload.trim();
    if payload.is_empty() {
        return SseLine::Ignore;
    }
    if payload == DONE_SENTINEL {
        return SseLine::Done;
    }
    SseLine::Data(payload)
}

// ── Wire types ─────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    /// Errors can arrive mid-stream, after a 200 status.
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    /// Thinking tokens (DeepSeek reasoning models).
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    /// Position of this call in the assistant's `tool_calls` array. Frames for
    /// the same call all carry the same index.
    #[serde(default)]
    index: u32,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    call_type: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

// ── Accumulator ────────────────────────────────────────────────────────────

/// A tool call being assembled from deltas.
#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    call_type: String,
    name: String,
    arguments: String,
}

/// Reassembles a stream of deltas into one [`LlmResponse`].
#[derive(Debug, Default)]
pub(crate) struct StreamAccumulator {
    text: String,
    thinking: String,
    tool_calls: BTreeMap<u32, PartialToolCall>,
    finish_reason: Option<String>,
    frames: usize,
}

impl StreamAccumulator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Number of data frames consumed so far — for the diagnostic log line.
    pub(crate) fn frames(&self) -> usize {
        self.frames
    }

    /// True once any content, thinking or tool-call fragment has arrived.
    /// Used to time first-token latency.
    pub(crate) fn has_content(&self) -> bool {
        !self.text.is_empty() || !self.thinking.is_empty() || !self.tool_calls.is_empty()
    }

    /// Feed one `data:` payload.
    ///
    /// A malformed frame is an error: silently dropping part of a completion
    /// would hand a truncated answer to the caller as if it were whole.
    pub(crate) fn push(&mut self, payload: &str) -> Result<(), IskinError> {
        let chunk: StreamChunk = serde_json::from_str(payload)
            .map_err(|e| IskinError::Llm(format!("stream parse error: {e}")))?;

        if let Some(error) = chunk.error {
            // The raw body may carry keys and user data. Log it, return a clean
            // message: error strings end up in later prompts.
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "[iskin_llm] error frame in stream: {error}"
            );
            return Err(IskinError::Llm(
                "DeepSeek returned an error mid-stream".to_string(),
            ));
        }

        self.frames += 1;

        let Some(choice) = chunk.choices.into_iter().next() else {
            // Usage-only or heartbeat frames carry no choices — not an error.
            return Ok(());
        };

        if let Some(reason) = choice.finish_reason {
            self.finish_reason = Some(reason);
        }
        if let Some(content) = choice.delta.content {
            self.text.push_str(&content);
        }
        if let Some(reasoning) = choice.delta.reasoning_content {
            self.thinking.push_str(&reasoning);
        }
        for delta in choice.delta.tool_calls.unwrap_or_default() {
            let call = self.tool_calls.entry(delta.index).or_default();
            // Identity fields arrive once, in the call's first frame. Later
            // frames repeat them as empty strings — never overwrite with those.
            if let Some(id) = delta.id.filter(|s| !s.is_empty()) {
                call.id = id;
            }
            if let Some(call_type) = delta.call_type.filter(|s| !s.is_empty()) {
                call.call_type = call_type;
            }
            if let Some(function) = delta.function {
                if let Some(name) = function.name.filter(|s| !s.is_empty()) {
                    // Spec-compliant providers send the name once, complete;
                    // some gateways repeat the whole call object on every
                    // frame. Append fragments, ignore exact repeats -- either
                    // way the name must not end up as "readread".
                    if call.name != name {
                        call.name.push_str(&name);
                    }
                }
                if let Some(arguments) = function.arguments {
                    call.arguments.push_str(&arguments);
                }
            }
        }

        Ok(())
    }

    /// Why the model stopped, when it said so (`stop`, `tool_calls`, `length`).
    pub(crate) fn finish_reason(&self) -> Option<&str> {
        self.finish_reason.as_deref()
    }

    /// Collapse the accumulated deltas into the response the caller expects.
    pub(crate) fn finish(self) -> LlmResponse {
        let tool_calls = self
            .tool_calls
            .into_values()
            .filter(|call| !call.name.is_empty())
            .map(|call| ToolCall {
                id: call.id,
                call_type: if call.call_type.is_empty() {
                    "function".to_string()
                } else {
                    call.call_type
                },
                function: ToolCallFunction {
                    name: call.name,
                    // A call with no arguments streamed at all still has to
                    // deserialize downstream: `{}` is the empty argument set.
                    arguments: if call.arguments.is_empty() {
                        "{}".to_string()
                    } else {
                        call.arguments
                    },
                },
            })
            .collect();

        LlmResponse {
            text: self.text,
            thinking: if self.thinking.is_empty() {
                None
            } else {
                Some(self.thinking)
            },
            tool_calls,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accumulate(lines: &[&str]) -> LlmResponse {
        let mut acc = StreamAccumulator::new();
        for line in lines {
            match classify_line(line) {
                SseLine::Data(payload) => acc.push(payload).expect("frame must parse"),
                SseLine::Done => break,
                SseLine::Ignore => {}
            }
        }
        acc.finish()
    }

    #[test]
    fn classifies_data_done_and_noise() {
        assert_eq!(classify_line("data: {\"a\":1}"), SseLine::Data("{\"a\":1}"));
        // No space after the colon is legal SSE.
        assert_eq!(classify_line("data:{\"a\":1}"), SseLine::Data("{\"a\":1}"));
        assert_eq!(classify_line("data: [DONE]"), SseLine::Done);
        assert_eq!(classify_line("data: [DONE]\r\n"), SseLine::Done);
        assert_eq!(classify_line(""), SseLine::Ignore);
        assert_eq!(classify_line("\n"), SseLine::Ignore);
        assert_eq!(classify_line(": keep-alive"), SseLine::Ignore);
        assert_eq!(classify_line("event: message"), SseLine::Ignore);
        assert_eq!(classify_line("data:"), SseLine::Ignore);
    }

    #[test]
    fn joins_content_fragments_in_order() {
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"Hel"}}]}"#,
            ": keep-alive",
            r#"data: {"choices":[{"delta":{"content":"lo, "}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"мир"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.text, "Hello, мир");
        assert!(response.thinking.is_none());
        assert!(response.tool_calls.is_empty());
    }

    #[test]
    fn separates_thinking_from_content() {
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"reasoning_content":"let me "}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning_content":"think"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"answer"}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.text, "answer");
        assert_eq!(response.thinking.as_deref(), Some("let me think"));
    }

    /// The reason streaming needs real code: arguments arrive in pieces.
    #[test]
    fn reassembles_fragmented_tool_call() {
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":": \"src/"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"main.rs\"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.tool_calls.len(), 1);
        let call = &response.tool_calls[0];
        assert_eq!(call.id, "call_a");
        assert_eq!(call.call_type, "function");
        assert_eq!(call.function.name, "read");
        assert_eq!(call.function.arguments, r#"{"path": "src/main.rs"}"#);
        // The arguments must be valid JSON after reassembly.
        serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            .expect("reassembled arguments must parse");
    }

    #[test]
    fn keeps_parallel_tool_calls_in_index_order() {
        // Frames for different calls interleave; index decides the order,
        // not arrival time.
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"write","arguments":"{\"b\":1}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":"{\"a\""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":2}"}}]}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].function.name, "read");
        assert_eq!(response.tool_calls[0].function.arguments, r#"{"a":2}"#);
        assert_eq!(response.tool_calls[1].function.name, "write");
        assert_eq!(response.tool_calls[1].function.arguments, r#"{"b":1}"#);
    }

    #[test]
    fn empty_arguments_become_an_empty_object() {
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"noop"}}]}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].function.arguments, "{}");
    }

    #[test]
    fn repeated_identity_frames_do_not_duplicate_the_name() {
        // Some gateways resend id/type/name on every delta instead of once.
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read","arguments":"{\"a\""}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read","arguments":":1}"}}]}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "c1");
        assert_eq!(response.tool_calls[0].function.name, "read");
        assert_eq!(response.tool_calls[0].function.arguments, r#"{"a":1}"#);
    }

    #[test]
    fn fragmented_tool_name_is_joined() {
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"cleanup_"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"fix_complete","arguments":"{}"}}]}}]}"#,
            "data: [DONE]",
        ]);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].function.name, "cleanup_fix_complete");
    }

    #[test]
    fn nameless_tool_call_is_dropped() {
        // A call whose name never arrived cannot be executed; keeping it would
        // surface as "unknown tool ''" far away from the cause.
        let response = accumulate(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#,
            "data: [DONE]",
        ]);
        assert!(response.tool_calls.is_empty());
    }

    #[test]
    fn frames_without_choices_are_not_an_error() {
        let mut acc = StreamAccumulator::new();
        acc.push(r#"{"usage":{"prompt_tokens":10},"choices":[]}"#)
            .expect("usage-only frame must be accepted");
        assert!(!acc.has_content());
    }

    #[test]
    fn malformed_frame_is_an_error() {
        let mut acc = StreamAccumulator::new();
        let err = acc
            .push("{not json")
            .expect_err("malformed frame must fail");
        match err {
            IskinError::Llm(message) => assert!(message.contains("stream parse error")),
            other => panic!("expected IskinError::Llm, got {other:?}"),
        }
    }

    #[test]
    fn error_frame_fails_without_leaking_the_body() {
        let mut acc = StreamAccumulator::new();
        let err = acc
            .push(r#"{"error":{"message":"bad key sk-secret-123","type":"auth"}}"#)
            .expect_err("error frame must fail");
        match err {
            IskinError::Llm(message) => {
                assert!(!message.contains("sk-secret-123"), "leaked: {message}");
                assert!(message.contains("mid-stream"), "got: {message}");
            }
            other => panic!("expected IskinError::Llm, got {other:?}"),
        }
    }

    #[test]
    fn tracks_frames_and_finish_reason() {
        let mut acc = StreamAccumulator::new();
        assert_eq!(acc.frames(), 0);
        assert!(!acc.has_content());
        acc.push(r#"{"choices":[{"delta":{"content":"x"}}]}"#)
            .expect("frame");
        assert!(acc.has_content());
        acc.push(r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#)
            .expect("frame");
        assert_eq!(acc.frames(), 2);
        assert_eq!(acc.finish_reason(), Some("length"));
    }
}
