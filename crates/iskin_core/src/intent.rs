//! Intent Decomposition — turns a raw user request into a concrete intent
//! or a clarification question via LLM (M2.6).
//!
//! The IntentDecomposer holds its own `LlmCaller` (separate from the Impl
//! worker's and the Planner's) so the Conversation stream can decompose
//! without borrowing any other stream's LLM.

use std::sync::Arc;

use iskin_prompts::render_intent_decomposition_prompt;
use iskin_types::traits::{LlmCaller, LlmRequest};
use iskin_types::DecomposedIntent;

/// The result of intent decomposition.
#[derive(Debug, Clone, PartialEq)]
pub enum IntentResult {
    /// A concrete, self-contained intent ready for the Main stream.
    Ready(DecomposedIntent),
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
    constraints: Option<Vec<String>>,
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
    llm: Arc<dyn LlmCaller + Send + Sync>,
}

impl IntentDecomposer {
    /// Build an intent decomposer with its own LLM caller.
    pub fn new(llm: Arc<dyn LlmCaller + Send + Sync>) -> Self {
        Self { llm }
    }

    /// Ask the LLM to decompose `history` into a concrete intent or a
    /// clarification question.
    ///
    /// `history` is the accumulated conversation so far: user messages and
    /// agent clarifications, most recent last. Agent entries are tagged so
    /// the LLM sees its own questions and can correlate answers.
    ///
    /// Never returns an error — graceful degradation: on LLM/parse failure
    /// falls back to the last user message as the raw intent.
    pub fn decompose(&self, history: &[String]) -> IntentResult {
        let conversation = history.join("\n");
        let prompt = render_intent_decomposition_prompt(&conversation);

        let response = match self.llm.call(LlmRequest { prompt }) {
            Ok(response) => response,
            Err(error) => {
                eprintln!("[intent_decomposer] LLM call failed: {error}");
                return IntentResult::Ready(fallback_intent(history));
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
                return IntentResult::Ready(fallback_intent(history));
            }
        };

        match raw.status.as_str() {
            "ready" => {
                let goal = raw.intent.unwrap_or_default();
                let goal = if goal.trim().is_empty() {
                    history.last().cloned().unwrap_or_default()
                } else {
                    goal
                };
                let constraints = raw.constraints.unwrap_or_default();
                IntentResult::Ready(DecomposedIntent {
                    goal,
                    constraints,
                    entities: Vec::new(),
                })
            }
            "clarify" => {
                let question = raw.question.unwrap_or_default();
                let question = if question.trim().is_empty() {
                    "Could you clarify what you mean?".to_string()
                } else {
                    question
                };
                IntentResult::Clarify(question)
            }
            _ => {
                eprintln!(
                    "[intent_decomposer] unknown status '{}', falling back to raw text",
                    raw.status
                );
                IntentResult::Ready(fallback_intent(history))
            }
        }
    }
}

/// Build a fallback intent from the last user message in the history.
fn fallback_intent(history: &[String]) -> DecomposedIntent {
    let goal = history.last().cloned().unwrap_or_default();
    DecomposedIntent {
        goal,
        constraints: Vec::new(),
        entities: Vec::new(),
    }
}

/// Parse the LLM's raw text into a [`RawDecompositionResponse`].
fn parse_decomposition_response(text: &str) -> Result<RawDecompositionResponse, String> {
    let json_block = crate::extract_json_block(text);
    serde_json::from_str(json_block).map_err(|e| format!("failed to parse: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MockLlmCaller;

    fn make_decomposer(llm: Arc<dyn LlmCaller + Send + Sync>) -> IntentDecomposer {
        IntentDecomposer::new(llm)
    }

    fn intent(goal: &str) -> IntentResult {
        IntentResult::Ready(DecomposedIntent {
            goal: goal.to_string(),
            constraints: Vec::new(),
            entities: Vec::new(),
        })
    }

    fn intent_with_constraints(goal: &str, constraints: Vec<&str>) -> IntentResult {
        IntentResult::Ready(DecomposedIntent {
            goal: goal.to_string(),
            constraints: constraints.iter().map(|s| s.to_string()).collect(),
            entities: Vec::new(),
        })
    }

    #[test]
    fn decomposer_returns_ready_for_clear_request() {
        let llm = MockLlmCaller::new(
            r#"{"status": "ready", "intent": "create a Rust crate called myapp with a hello world main.rs"}"#,
        );
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["create a hello world rust project".to_string()]);
        assert_eq!(
            result,
            intent("create a Rust crate called myapp with a hello world main.rs")
        );
    }

    #[test]
    fn decomposer_extracts_constraints() {
        let llm = MockLlmCaller::new(
            r#"{"status": "ready", "intent": "refactor the auth module", "constraints": ["use Rust", "keep backward compatibility", "add tests"]}"#,
        );
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer
            .decompose(&["refactor auth, use Rust, keep backward compat, add tests".to_string()]);
        assert_eq!(
            result,
            intent_with_constraints(
                "refactor the auth module",
                vec!["use Rust", "keep backward compatibility", "add tests"]
            )
        );
    }

    #[test]
    fn decomposer_returns_clarify_for_vague_request() {
        let llm = MockLlmCaller::new(
            r#"{"status": "clarify", "question": "What file or project should I fix?"}"#,
        );
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["fix it".to_string()]);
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
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["build".to_string()]);
        assert_eq!(result, intent("build the project with cargo"));
    }

    #[test]
    fn decomposer_falls_back_on_empty_intent() {
        let llm = MockLlmCaller::new(r#"{"status": "ready", "intent": ""}"#);
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["do something".to_string()]);
        assert_eq!(result, intent("do something"));
    }

    #[test]
    fn decomposer_falls_back_on_unknown_status() {
        let llm = MockLlmCaller::new(r#"{"status": "thinking", "intent": "maybe"}"#);
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["hello".to_string()]);
        assert_eq!(result, intent("hello"));
    }

    #[test]
    fn decomposer_accumulates_multiturn_history() {
        let llm = MockLlmCaller::new(
            r#"{"status": "ready", "intent": "fix the build error in crates/iskin_prompts/src/lib.rs"}"#,
        );
        let decomposer = make_decomposer(Arc::new(llm));
        let history = vec![
            "fix it".to_string(),
            "the build is failing".to_string(),
            "in iskin_prompts".to_string(),
        ];
        let result = decomposer.decompose(&history);
        assert_eq!(
            result,
            intent("fix the build error in crates/iskin_prompts/src/lib.rs")
        );
    }

    #[test]
    fn decomposer_clarify_uses_default_question_when_empty() {
        let llm = MockLlmCaller::new(r#"{"status": "clarify", "question": ""}"#);
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["something vague".to_string()]);
        assert!(matches!(result, IntentResult::Clarify(_)));
        if let IntentResult::Clarify(question) = result {
            assert!(!question.is_empty(), "question must not be empty");
        }
    }

    #[test]
    fn decomposer_falls_back_on_invalid_json() {
        let llm = MockLlmCaller::new("not json");
        let decomposer = make_decomposer(Arc::new(llm));
        let result = decomposer.decompose(&["build".to_string()]);
        assert_eq!(result, intent("build"));
    }

    #[test]
    fn decomposer_falls_back_on_llm_error() {
        use crate::test_support::MockLlmCallerError;
        let decomposer = make_decomposer(Arc::new(MockLlmCallerError));
        let result = decomposer.decompose(&["build".to_string()]);
        assert_eq!(result, intent("build"));
    }
}
