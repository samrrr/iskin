//! Intent Decomposition — turns a raw user request into a concrete intent
//! or a clarification question via LLM (M2.6).
//!
//! The IntentDecomposer holds its own `LlmCaller` (separate from the Impl
//! worker's and the Planner's) so the Conversation stream can decompose
//! without borrowing any other stream's LLM.

use iskin_prompts::render_intent_decomposition_prompt;
use iskin_types::traits::{IskinError, LlmCaller, LlmRequest};

/// The result of intent decomposition.
#[derive(Debug, Clone, PartialEq)]
pub enum IntentResult {
    /// A concrete, self-contained intent ready for the Main stream.
    Ready(String),
    /// A clarification question to send back to the user.
    Clarify(String),
}

/// JSON shape the LLM must produce.
#[derive(Debug, serde::Deserialize)]
struct RawDecompositionResponse {
    status: String,
    #[serde(default)]
    intent: Option<String>,
    #[serde(default)]
    question: Option<String>,
}

/// Decomposes raw user requests into concrete intents or clarification
/// questions.
///
/// Carries its own `LlmCaller` — the Conversation stream uses this to call
/// the LLM for intent decomposition, independently of the Impl worker and
/// the Planner.
pub struct IntentDecomposer {
    llm: Box<dyn LlmCaller + Send + Sync>,
}

impl IntentDecomposer {
    /// Build an intent decomposer with its own LLM caller.
    pub fn new(llm: Box<dyn LlmCaller + Send + Sync>) -> Self {
        Self { llm }
    }

    /// Ask the LLM to decompose `user_message` into a concrete intent or
    /// a clarification question.
    ///
    /// `history` is the accumulated conversation so far (multi-turn
    /// clarification). Each entry is a user message; the last entry is the
    /// current message.
    pub fn decompose(&self, history: &[String]) -> Result<IntentResult, IskinError> {
        let conversation = history.join("\n");
        let prompt = render_intent_decomposition_prompt(&conversation);
        let response = match self.llm.call(LlmRequest { prompt }) {
            Ok(response) => response,
            Err(error) => {
                eprintln!("[intent_decomposer] LLM call failed: {error}");
                // Fall back to treating the last user message as the raw
                // intent — better than failing the whole request.
                return Ok(IntentResult::Ready(
                    history.last().cloned().unwrap_or_default(),
                ));
            }
        };

        let raw = match parse_decomposition_response(&response.text) {
            Ok(raw) => raw,
            Err(parse_error) => {
                eprintln!(
                    "[intent_decomposer] failed to parse LLM response, falling back to raw text: \
                     {parse_error}. Raw text (first 300 chars): {}",
                    crate::truncate_chars(&response.text, 300)
                );
                // On parse failure, treat the raw message as the intent — don't
                // lose the user's request.
                return Ok(IntentResult::Ready(
                    history.last().cloned().unwrap_or_default(),
                ));
            }
        };

        match raw.status.as_str() {
            "ready" => {
                let intent = raw.intent.unwrap_or_default();
                if intent.trim().is_empty() {
                    Ok(IntentResult::Ready(
                        history.last().cloned().unwrap_or_default(),
                    ))
                } else {
                    Ok(IntentResult::Ready(intent))
                }
            }
            "clarify" => {
                let question = raw.question.unwrap_or_default();
                let question = if question.trim().is_empty() {
                    "Could you clarify what you mean?".to_string()
                } else {
                    question
                };
                Ok(IntentResult::Clarify(question))
            }
            _ => {
                eprintln!(
                    "[intent_decomposer] unknown status '{}', falling back to raw text",
                    raw.status
                );
                Ok(IntentResult::Ready(
                    history.last().cloned().unwrap_or_default(),
                ))
            }
        }
    }
}

/// Parse the LLM's raw text into a [`RawDecompositionResponse`].
fn parse_decomposition_response(text: &str) -> Result<RawDecompositionResponse, IskinError> {
    let json_block = crate::extract_json_block(text);
    serde_json::from_str(json_block).map_err(|parse_error| {
        IskinError::Llm(format!(
            "failed to parse intent decomposition JSON: {parse_error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MockLlmCaller;

    #[test]
    fn decomposer_returns_ready_for_clear_request() {
        let llm = MockLlmCaller::new(
            r#"{"status": "ready", "intent": "create a Rust crate called myapp with a hello world main.rs"}"#,
        );
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["create a hello world rust project".to_string()])
            .expect("decomposition must succeed");
        assert_eq!(
            result,
            IntentResult::Ready(
                "create a Rust crate called myapp with a hello world main.rs".to_string()
            )
        );
    }

    #[test]
    fn decomposer_returns_clarify_for_vague_request() {
        let llm = MockLlmCaller::new(
            r#"{"status": "clarify", "question": "What file or project should I fix?"}"#,
        );
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["fix it".to_string()])
            .expect("decomposition must succeed");
        assert_eq!(
            result,
            IntentResult::Clarify("What file or project should I fix?".to_string())
        );
    }

    #[test]
    fn decomposer_parses_json_in_markdown_fence() {
        let fenced = concat!(
            "```json\n",
            r#"{"status": "ready", "intent": "build the project with cargo"}"#,
            "\n```"
        );
        let llm = MockLlmCaller::new(fenced);
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["build".to_string()])
            .expect("decomposition must succeed");
        assert_eq!(
            result,
            IntentResult::Ready("build the project with cargo".to_string())
        );
    }

    #[test]
    fn decomposer_falls_back_on_empty_intent() {
        let llm = MockLlmCaller::new(r#"{"status": "ready", "intent": ""}"#);
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["do something".to_string()])
            .expect("decomposition must succeed");
        assert_eq!(result, IntentResult::Ready("do something".to_string()));
    }

    #[test]
    fn decomposer_falls_back_on_unknown_status() {
        let llm = MockLlmCaller::new(r#"{"status": "thinking", "intent": "maybe"}"#);
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["hello".to_string()])
            .expect("decomposition must succeed");
        assert_eq!(result, IntentResult::Ready("hello".to_string()));
    }

    #[test]
    fn decomposer_accumulates_multiturn_history() {
        let llm = MockLlmCaller::new(
            r#"{"status": "ready", "intent": "fix the build error in crates/iskin_prompts/src/lib.rs"}"#,
        );
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let history = vec![
            "fix it".to_string(),
            "the build is failing".to_string(),
            "in iskin_prompts".to_string(),
        ];
        let result = decomposer
            .decompose(&history)
            .expect("decomposition must succeed");
        assert_eq!(
            result,
            IntentResult::Ready(
                "fix the build error in crates/iskin_prompts/src/lib.rs".to_string()
            )
        );
    }

    #[test]
    fn decomposer_clarify_uses_default_question_when_empty() {
        let llm = MockLlmCaller::new(r#"{"status": "clarify", "question": ""}"#);
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["something vague".to_string()])
            .expect("decomposition must succeed");
        assert!(matches!(result, IntentResult::Clarify(_)));
        if let IntentResult::Clarify(question) = result {
            assert!(!question.is_empty(), "question must not be empty");
        }
    }

    #[test]
    fn decomposer_falls_back_on_invalid_json() {
        let llm = MockLlmCaller::new("not json");
        let decomposer = IntentDecomposer::new(Box::new(llm));
        let result = decomposer
            .decompose(&["build".to_string()])
            .expect("decomposition must not fail on invalid JSON");
        // Falls back to raw text.
        assert_eq!(result, IntentResult::Ready("build".to_string()));
    }

    #[test]
    fn decomposer_falls_back_on_llm_error() {
        use crate::test_support::MockLlmCallerError;
        let decomposer = IntentDecomposer::new(Box::new(MockLlmCallerError));
        let result = decomposer
            .decompose(&["build".to_string()])
            .expect("decomposition must not fail on LLM error");
        assert_eq!(result, IntentResult::Ready("build".to_string()));
    }
}
