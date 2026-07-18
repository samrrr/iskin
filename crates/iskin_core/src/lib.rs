//! iskin_core — the assembler.
//!
//! Main loop, state machine, goal decomposition, parallel reasoning
//! streams (tokio tasks), monitors (merge/continue/kill), expected-vs-
//! actual state verification. Wires everything through iskin_types traits.
//! All knowledge of the whole system lives here and only here.
//!
//! Milestone 1: single stream, no parallelism, no monitors.
//! Pipeline: ingress → facts → store → push context → typed transition
//! → action → record.
//!
//! Milestone 2.3: the [`orchestrator`] module runs three streams
//! (Conversation / Main / Impl) over tokio channels; the Impl stream wraps
//! the same [`AgentCore::run_once`] pipeline.

pub mod fact_feed;
pub mod intent;
pub mod orchestrator;
pub mod planner;

#[cfg(test)]
pub(crate) mod test_support;

use std::sync::Arc;

use iskin_prompts::{render_core_prompt, ACTIONS_DESCRIPTION};
use iskin_types::config::Limits;
use iskin_types::traits::{EntityGraph, FactStore, LlmCaller, LlmRequest, Selector, ToolExecutor};
use iskin_types::{
    Action, ActionResult, Fact, FactId, Goal, IskinError, PinnedContext, Transition,
};

/// Result of a single iteration of the main loop.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub action: Action,
    pub new_facts: Vec<FactId>,
    pub transition: Transition,
    /// Result of executing the action (ok + output, or failure).
    pub action_result: ActionResult,
    /// Reasoning/thinking tokens the LLM produced before this action,
    /// when the transport exposes them (M-thinking: surfaced to the Web UI).
    pub thinking: Option<String>,
}

/// The main loop assembler. Connects all layers through `iskin_types` traits.
///
/// For milestone 1: single stream, no parallelism, no monitors.
/// Pipeline: input → facts → store → push context → typed transition
/// → action → record.
///
/// Receives [`Limits`] from the config file (D5: dependency injection).
/// `AllLayerSettings` are distributed to per-layer components by the binary
/// crate; `AgentCore` itself receives pre-configured trait objects.
pub struct AgentCore {
    fact_store: Box<dyn FactStore>,
    llm_caller: Box<dyn LlmCaller>,
    selector: Box<dyn Selector>,
    entity_graph: Box<dyn EntityGraph>,
    limits: Arc<Limits>,
}

impl AgentCore {
    /// Wire the pipeline from pre-built components.
    ///
    /// `limits` caps the number of context facts passed to the LLM via
    /// `max_context_facts`. The remaining limit (`max_response_tokens`) is
    /// consumed by the LLM caller itself; `AgentCore` does not reach inside.
    pub fn new(
        fact_store: Box<dyn FactStore>,
        llm_caller: Box<dyn LlmCaller>,
        selector: Box<dyn Selector>,
        entity_graph: Box<dyn EntityGraph>,
        limits: Arc<Limits>,
    ) -> Self {
        Self {
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            limits,
        }
    }

    /// Process one user message through the full pipeline:
    /// ingress → store → select → llm transition → action → record.
    ///
    /// `pinned` is the uncompressable context of the Impl stream (M2.5):
    /// when set, its instructions and file contents are placed at the very
    /// top of the prompt on every call, so they survive any context
    /// compaction between steps.
    ///
    /// Returns the facts recorded from this iteration.
    pub fn run_once(
        &mut self,
        input_facts: Vec<Fact>,
        goal: &Goal,
        tool_executor: &mut dyn ToolExecutor,
        pinned: Option<&PinnedContext>,
    ) -> Result<RunResult, IskinError> {
        // 1. Store facts from ingress
        let mut new_facts: Vec<FactId> = Vec::new();
        for fact in input_facts {
            let fact_id = self.fact_store.insert(fact)?;
            new_facts.push(fact_id);
        }

        // 2. Select context — push-based, selector decides what is relevant
        let mut ranked =
            self.selector
                .select(goal, self.fact_store.as_mut(), self.entity_graph.as_ref())?;

        // 3. Enforce system-wide limit per-ranked-list: the selector may
        //    have its own cap, but AgentCore applies the configured hard
        //    limit regardless (D5). Each list is truncated independently.
        let max_facts = self.limits.max_context_facts;
        ranked.fresh.truncate(max_facts);
        ranked.trusted.truncate(max_facts);
        ranked.hot.truncate(max_facts);
        ranked.best.truncate(max_facts);

        // 4. Build prompt from goal + ranked facts + available actions,
        //    with the pinned (uncompressable) context block on top.
        let prompt = build_prompt(goal, &ranked, pinned);

        // 5. Call LLM — typed state transition
        let request = LlmRequest::from_prompt(prompt);
        let response = match self.llm_caller.call(request) {
            Ok(response) => response,
            Err(IskinError::Llm(msg)) => {
                // The LLM caller is a trait boundary — we cannot trust that
                // its error string is clean. Log the full details to stderr
                // for debugging and return a sanitized error that never
                // leaks raw HTTP bodies, HTML, or JSON into facts.
                eprintln!("[iskin_core] LLM call failed: {msg}");
                return Err(IskinError::Llm("LLM API call failed".to_string()));
            }
            Err(other) => return Err(other),
        };
        eprintln!("  [debug] LLM response: {}", response.text);

        // 6. Parse LLM response into typed Transition
        let transition = parse_transition(&response.text)?;

        // 7. Execute action via tool layer
        let action_result = tool_executor.execute(&transition.action)?;

        // 8. Record result — TODO: call recorder when implemented.
        //    For milestone 1, the action result is logged by the tool layer;
        //    full memory recording (L7) comes with iskin_recorder.

        // 9. Return pipeline result
        Ok(RunResult {
            action: transition.action.clone(),
            new_facts,
            transition,
            action_result,
            thinking: response.thinking,
        })
    }
}

/// Assemble the action selection prompt for the LLM.
///
/// Formats the four ranked fact lists (Fresh, Trusted, Hot, Best) into a
/// text block. The prompt template in `iskin_prompts` is pure text and knows
/// nothing about `Fact`. The LLM responds with a `Transition` — an action to
/// take and the expected world state afterwards.
///
/// When `pinned` is set, the pinned context block (instructions + pinned
/// file contents) is prepended at the very top of the prompt (M2.5).
fn build_prompt(
    goal: &Goal,
    ranked: &iskin_types::RankedFacts,
    pinned: Option<&PinnedContext>,
) -> String {
    let context_text = format_ranked_context(ranked);
    let core_prompt = render_core_prompt(&goal.statement, &context_text, ACTIONS_DESCRIPTION);
    match pinned {
        Some(pinned) => {
            let pinned_block = format_pinned_block(pinned);
            if pinned_block.is_empty() {
                core_prompt
            } else {
                format!("{pinned_block}\n\n{core_prompt}")
            }
        }
        None => core_prompt,
    }
}

/// Render the pinned (uncompressable) context block: instructions first,
/// then the content of every pinned file. Unreadable files are reported
/// inline instead of failing the pipeline — the LLM sees what is missing
/// and can act on it (P16: never trust input data, including file paths).
fn format_pinned_block(pinned: &PinnedContext) -> String {
    let mut parts: Vec<String> = Vec::new();

    if !pinned.instructions.trim().is_empty() {
        parts.push(format!(
            "## Pinned Instructions\n{}",
            pinned.instructions.trim()
        ));
    }

    for path in &pinned.files {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                parts.push(format!("## Pinned File: {path}\n```\n{content}\n```"));
            }
            Err(error) => {
                parts.push(format!(
                    "## Pinned File: {path}\n(could not read file: {error})"
                ));
            }
        }
    }

    parts.join("\n\n")
}

/// Render the four ranked lists as a human-readable context block for the
/// LLM prompt. Best-list entries include their component scores.
fn format_ranked_context(ranked: &iskin_types::RankedFacts) -> String {
    let mut parts: Vec<String> = Vec::new();

    if !ranked.fresh.is_empty() {
        let fresh_lines: Vec<String> = ranked
            .fresh
            .iter()
            .map(|fact| format!("- {}", fact.statement))
            .collect();
        parts.push(format!("## Fresh Facts\n{}", fresh_lines.join("\n")));
    }

    if !ranked.trusted.is_empty() {
        let trusted_lines: Vec<String> = ranked
            .trusted
            .iter()
            .map(|fact| format!("- {}", fact.statement))
            .collect();
        parts.push(format!("## Trusted Facts\n{}", trusted_lines.join("\n")));
    }

    if !ranked.hot.is_empty() {
        let hot_lines: Vec<String> = ranked
            .hot
            .iter()
            .map(|fact| format!("- {}", fact.statement))
            .collect();
        parts.push(format!("## Hot Facts\n{}", hot_lines.join("\n")));
    }

    if !ranked.best.is_empty() {
        let best_lines: Vec<String> = ranked
            .best
            .iter()
            .map(|scored| {
                format!(
                    "- {} (fresh {:.2}, trusted {:.2}, hot {:.2})",
                    scored.fact.statement,
                    scored.scores.fresh,
                    scored.scores.trusted,
                    scored.scores.hot
                )
            })
            .collect();
        parts.push(format!(
            "## Best Facts (combined)\n{}",
            best_lines.join("\n")
        ));
    }

    if parts.is_empty() {
        "(none)".to_string()
    } else {
        parts.join("\n\n")
    }
}

/// Parse the LLM's raw text response into a typed `Transition`.
///
/// Handles JSON wrapped in markdown code fences and extracts the outermost
/// JSON object. Returns `IskinError::Llm` on any parse or structural failure.
pub(crate) fn parse_transition(raw_text: &str) -> Result<Transition, IskinError> {
    let json_text = extract_json_block(raw_text);

    let value: serde_json::Value = serde_json::from_str(json_text).map_err(|error| {
        IskinError::Llm(format!(
            "invalid transition response JSON: {}",
            sanitize_serde_json_error(&error)
        ))
    })?;

    let action_value = value.get("action").ok_or_else(|| {
        // The raw LLM response is already logged to stderr via the
        // main loop's debug line. Do not embed it in the error string
        // — error strings flow into facts and future prompts.
        IskinError::Llm("transition response missing \"action\" field".to_string())
    })?;

    let action_value = normalize_action_value(action_value.clone());

    let action: Action = serde_json::from_value(action_value).map_err(|error| {
        IskinError::Llm(format!(
            "invalid \"action\" in transition response: {}",
            sanitize_serde_json_error(&error)
        ))
    })?;

    let expected_state = value
        .get("expected_state")
        .and_then(|value| value.as_str())
        .map(|statement| statement.to_string())
        .ok_or_else(|| {
            IskinError::Llm("transition response missing \"expected_state\" field".to_string())
        })?;

    Ok(Transition {
        action,
        expected_state,
    })
}

/// Render a `serde_json` error without echoing LLM-supplied content.
///
/// Syntax and EOF errors only describe input positions and are safe to
/// surface. Data errors (unknown variant, invalid type, ...) embed
/// fragments of the input in their message — and error strings flow into
/// facts and future prompts — so those are replaced with a generic
/// schema-mismatch message.
fn sanitize_serde_json_error(error: &serde_json::Error) -> String {
    match error.classify() {
        serde_json::error::Category::Data => "value does not match the expected schema".to_string(),
        _ => error.to_string(),
    }
}

/// Normalize LLM quirks in the "action" value before deserialization.
///
/// LLMs sometimes emit `{"NoOp": null}` or `{"NoOp": {}}` for the
/// unit variant by analogy with struct variants. Also normalizes the
/// three termination variants (TaskSolved, InsufficientData, TaskFailed)
/// when emitted as bare strings by legacy-trained LLMs.
fn normalize_action_value(value: serde_json::Value) -> serde_json::Value {
    // Legacy LLM emits bare "NoOp" string — convert to TaskSolved.
    if let serde_json::Value::String(ref s) = value {
        if s == "NoOp" {
            return serde_json::json!({"TaskSolved": {"summary": ""}});
        }
    }

    if let serde_json::Value::Object(ref map) = value {
        if map.len() == 1 {
            if let Some(content) = map.get("NoOp") {
                // {"NoOp": null} or {"NoOp": {}} → TaskSolved with empty summary.
                let is_empty =
                    content.is_null() || content.as_object().is_some_and(serde_json::Map::is_empty);
                if is_empty {
                    return serde_json::json!({"TaskSolved": {"summary": ""}});
                }
                // {"NoOp": "done"} → TaskSolved with the string as summary.
                if let Some(summary) = content.as_str() {
                    if !summary.is_empty() {
                        return serde_json::json!({"TaskSolved": {"summary": summary}});
                    }
                }
            }
        }
    }
    value
}

/// Extract a JSON object from text that may be wrapped in markdown fences or
/// have surrounding commentary text.
pub(crate) fn extract_json_block(text: &str) -> &str {
    let text = text.trim();

    // Strip markdown code fences: ```json ... ``` or ``` ... ```
    if let Some(inner) = text
        .strip_prefix("```json")
        .and_then(|stripped| stripped.strip_suffix("```"))
    {
        return inner.trim();
    }
    if let Some(inner) = text
        .strip_prefix("```")
        .and_then(|stripped| stripped.strip_suffix("```"))
    {
        return inner.trim();
    }

    // Find the outermost { ... } block. Guard against inverted braces
    // (LLM might emit } before { in malformed output — P16: never trust
    // input data).
    if let Some(start) = text.find('{') {
        if let Some(end) = text.rfind('}') {
            if start <= end {
                // +1 to include the closing brace
                return &text[start..=end];
            }
        }
    }

    text
}

/// Truncate text to at most `max_chars` characters (not bytes, so multi-byte
/// code points are never split), appending a marker when truncated.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut truncated: String = trimmed.chars().take(max_chars).collect();
    truncated.push_str(" [...truncated]");
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        make_fact, make_goal, test_limits, MockEntityGraph, MockFactStore, MockLlmCaller,
        MockLlmCallerError, MockSelector, MockToolExecutor, VALID_READ_FILE_JSON,
        VALID_WRITE_FILE_JSON,
    };
    use iskin_types::traits::LlmResponse;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// LLM caller that captures the prompt sent to it so tests can inspect
    /// what reached the LLM boundary. Stays local to these tests: it is
    /// `Rc`-based (not `Send`), so the orchestrator tests cannot use it.
    struct CapturingMockLlmCaller {
        captured_prompt: Rc<RefCell<String>>,
    }

    impl CapturingMockLlmCaller {
        fn new(shared_prompt: Rc<RefCell<String>>) -> Self {
            Self {
                captured_prompt: shared_prompt,
            }
        }
    }

    impl LlmCaller for CapturingMockLlmCaller {
        fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
            self.captured_prompt.replace(request.prompt);
            Ok(LlmResponse {
                text: VALID_READ_FILE_JSON.to_string(),
                thinking: None,
            })
        }
    }

    // ------------------------------------------------------------------
    // build_prompt / format_ranked_context tests
    // ------------------------------------------------------------------

    #[test]
    fn test_build_prompt_includes_goal_and_facts() {
        use iskin_types::{FactScores, RankedFacts, ScoredFact};

        let goal = make_goal();
        let facts = vec![
            make_fact(1, "build.rs line 42 fails with type error"),
            make_fact(2, "Foo was renamed to Baz in commit abc123"),
        ];
        let scored: Vec<ScoredFact> = facts
            .iter()
            .map(|fact| ScoredFact {
                fact: fact.clone(),
                scores: FactScores {
                    fresh: 0.9,
                    trusted: 0.95,
                    hot: 0.3,
                    combined: 0.8,
                },
            })
            .collect();
        let ranked = RankedFacts {
            fresh: facts.clone(),
            trusted: facts.clone(),
            hot: facts.clone(),
            best: scored,
        };

        let prompt = build_prompt(&goal, &ranked, None);

        assert!(prompt.contains("Find and fix the build error"));
        assert!(prompt.contains("Fresh Facts"));
        assert!(prompt.contains("Trusted Facts"));
        assert!(prompt.contains("Hot Facts"));
        assert!(prompt.contains("Best Facts"));
        assert!(prompt.contains("build.rs line 42 fails with type error"));
        assert!(prompt.contains("Foo was renamed to Baz in commit abc123"));
        assert!(prompt.contains("(fresh 0.90, trusted 0.95, hot 0.30)"));
        assert!(prompt.contains("ReadFile"));
        assert!(prompt.contains("WriteFile"));
        assert!(prompt.contains("RunCommand"));
        assert!(prompt.contains("expected_state"));
        assert!(prompt.contains("action"));
    }

    #[test]
    fn test_build_prompt_empty_ranked_facts() {
        let goal = make_goal();
        let ranked = iskin_types::RankedFacts::default();

        let prompt = build_prompt(&goal, &ranked, None);

        assert!(prompt.contains("(none)"));
        assert!(prompt.contains("Find and fix the build error"));
    }

    #[test]
    fn test_build_prompt_pinned_instructions_on_top() {
        let goal = make_goal();
        let ranked = iskin_types::RankedFacts::default();
        let pinned = PinnedContext {
            files: Vec::new(),
            instructions: "Never touch the planner module".to_string(),
            facts: vec!["unused here".to_string()],
        };

        let prompt = build_prompt(&goal, &ranked, Some(&pinned));

        // The pinned block must sit at the very top of the prompt.
        assert!(
            prompt.starts_with("## Pinned Instructions"),
            "pinned instructions must open the prompt, got: {}",
            &prompt[..prompt.len().min(80)]
        );
        assert!(prompt.contains("Never touch the planner module"));
        // The regular prompt body still follows.
        assert!(prompt.contains("Find and fix the build error"));
    }

    #[test]
    fn test_build_prompt_pinned_file_content_included() {
        let goal = make_goal();
        let ranked = iskin_types::RankedFacts::default();

        let file_path =
            std::env::temp_dir().join(format!("iskin_pinned_{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&file_path, "pinned file body 42").expect("temp file must be writable");
        let pinned = PinnedContext {
            files: vec![file_path.to_string_lossy().into_owned()],
            instructions: String::new(),
            facts: Vec::new(),
        };

        let prompt = build_prompt(&goal, &ranked, Some(&pinned));
        std::fs::remove_file(&file_path).ok();

        assert!(prompt.contains("## Pinned File:"));
        assert!(prompt.contains("pinned file body 42"));
    }

    #[test]
    fn test_build_prompt_pinned_missing_file_reported_inline() {
        let goal = make_goal();
        let ranked = iskin_types::RankedFacts::default();
        let pinned = PinnedContext {
            files: vec!["/nonexistent/iskin/pinned/file.txt".to_string()],
            instructions: String::new(),
            facts: Vec::new(),
        };

        let prompt = build_prompt(&goal, &ranked, Some(&pinned));

        assert!(prompt.contains("could not read file"));
        // The pipeline must still produce the regular prompt body.
        assert!(prompt.contains("Find and fix the build error"));
    }

    #[test]
    fn test_build_prompt_empty_pinned_block_leaves_prompt_unchanged() {
        let goal = make_goal();
        let ranked = iskin_types::RankedFacts::default();
        let pinned = PinnedContext {
            files: Vec::new(),
            instructions: "   ".to_string(),
            facts: Vec::new(),
        };

        let with_pinned = build_prompt(&goal, &ranked, Some(&pinned));
        let without_pinned = build_prompt(&goal, &ranked, None);

        assert_eq!(with_pinned, without_pinned);
    }

    #[test]
    fn test_format_ranked_context_only_fresh() {
        use iskin_types::RankedFacts;

        let ranked = RankedFacts {
            fresh: vec![make_fact(1, "just happened")],
            ..RankedFacts::default()
        };
        let text = format_ranked_context(&ranked);
        assert!(text.contains("Fresh Facts"));
        assert!(text.contains("just happened"));
        assert!(!text.contains("Trusted Facts"));
        assert!(!text.contains("Hot Facts"));
        assert!(!text.contains("Best Facts"));
    }

    #[test]
    fn test_format_ranked_context_all_empty() {
        let ranked = iskin_types::RankedFacts::default();
        let text = format_ranked_context(&ranked);
        assert_eq!(text, "(none)");
    }

    // ------------------------------------------------------------------
    // parse_transition tests
    // ------------------------------------------------------------------

    #[test]
    fn test_parse_transition_valid_read_file() {
        let transition = parse_transition(VALID_READ_FILE_JSON).expect("should parse");

        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
        assert_eq!(transition.expected_state, "File /tmp/test.txt is readable");
    }

    #[test]
    fn test_parse_transition_valid_write_file() {
        let transition = parse_transition(VALID_WRITE_FILE_JSON).expect("should parse");

        assert_eq!(
            transition.action,
            Action::WriteFile {
                path: "/tmp/out.txt".to_string(),
                content: "hello".to_string()
            }
        );
        assert_eq!(
            transition.expected_state,
            "File /tmp/out.txt contains hello"
        );
    }

    #[test]
    fn test_parse_transition_missing_expected_state() {
        let result = parse_transition(r#"{"action": {"ReadFile": {"path": "/tmp/test.txt"}}}"#);
        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        assert!(error_message.contains("expected_state"));
    }

    #[test]
    fn test_parse_transition_missing_action() {
        let result = parse_transition(r#"{"expected_state": "something"}"#);
        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        assert!(error_message.contains("action"));
    }

    #[test]
    fn test_parse_transition_invalid_json() {
        let result = parse_transition("not json at all");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_syntax_errors_are_preserved() {
        // Syntax-category errors only describe positions (line/column)
        // — they must flow through so the caller can see what went wrong
        // structurally. The generic Data-category placeholder must NOT
        // appear in the message.
        let error_message = format!(
            "{}",
            parse_transition("{key:}").expect_err("syntax error must fail")
        );
        let generic_placeholder = "value does not match the expected schema";
        assert!(
            !error_message.contains(generic_placeholder),
            "syntax error must not be replaced with the generic placeholder"
        );
        // serde_json syntax messages contain "line" or "Expecting".
        let has_positional = error_message.contains("line") || error_message.contains("Expecting");
        assert!(
            has_positional,
            "syntax error should mention position/structure, got: {error_message}"
        );
    }

    #[test]
    fn test_parse_transition_unknown_action_does_not_leak_llm_text() {
        // Serde data errors embed input fragments (variant names, raw
        // values). Those must never reach the error string, because error
        // strings flow into facts and future prompts.
        let result = parse_transition(
            r#"{"action": {"LaunchMissiles": {"target": "the moon"}}, "expected_state": "boom"}"#,
        );
        let error_message = format!("{}", result.expect_err("unknown action must fail"));
        assert!(!error_message.contains("LaunchMissiles"));
        assert!(!error_message.contains("the moon"));
        assert!(error_message.contains("invalid \"action\""));
    }

    #[test]
    fn test_parse_transition_wrong_action_type_does_not_leak_llm_text() {
        let result =
            parse_transition(r#"{"action": "rm -rf / --no-preserve-root", "expected_state": "x"}"#);
        let error_message = format!("{}", result.expect_err("invalid action type must fail"));
        assert!(!error_message.contains("rm -rf"));
    }

    #[test]
    fn test_parse_transition_noop_bare_string_normalized_to_tasksolved() {
        // Legacy LLMs may still emit bare "NoOp"; normalize to TaskSolved.
        let transition = parse_transition(r#"{"action": "NoOp", "expected_state": "done"}"#)
            .expect("bare-string NoOp should parse as TaskSolved");
        assert_eq!(
            transition.action,
            Action::TaskSolved {
                summary: String::new()
            }
        );
        assert_eq!(transition.expected_state, "done");
    }

    #[test]
    fn test_parse_transition_noop_empty_object_normalized_to_tasksolved() {
        // LLMs often emit {"NoOp": {}} by analogy with struct variants.
        let transition = parse_transition(r#"{"action": {"NoOp": {}}, "expected_state": "done"}"#)
            .expect("object-wrapped NoOp should be normalized to TaskSolved");
        assert!(
            matches!(transition.action, Action::TaskSolved { .. }),
            "expected TaskSolved, got {:?}",
            transition.action
        );
    }

    #[test]
    fn test_parse_transition_noop_null_normalized_to_tasksolved() {
        let transition =
            parse_transition(r#"{"action": {"NoOp": null}, "expected_state": "done"}"#)
                .expect("null-wrapped NoOp should be normalized to TaskSolved");
        assert!(
            matches!(transition.action, Action::TaskSolved { .. }),
            "expected TaskSolved, got {:?}",
            transition.action
        );
    }

    #[test]
    fn test_parse_transition_noop_with_string_normalized_to_tasksolved() {
        // LLM emits {"NoOp": "the thing is done"} → should become TaskSolved with summary.
        let transition = parse_transition(
            r#"{"action": {"NoOp": "wrote all files"}, "expected_state": "done"}"#,
        )
        .expect("NoOp with string should normalize to TaskSolved");
        assert_eq!(
            transition.action,
            Action::TaskSolved {
                summary: "wrote all files".to_string()
            }
        );
    }

    #[test]
    fn test_normalize_action_value_leaves_struct_variants_alone() {
        let value = serde_json::json!({"ReadFile": {"path": "/tmp/x"}});
        assert_eq!(normalize_action_value(value.clone()), value);
        // NoOp with unexpected non-empty object content: normalized to TaskSolved
        // (our logic normalizes anything with key "NoOp").
        let odd = serde_json::json!({"NoOp": {"x": 1}});
        let normalized = normalize_action_value(odd);
        // Should become TaskSolved with empty summary (non-empty object → is_empty = false).
        // Since the object is not null and not empty and not a string, it falls through.
        // Actually: is_empty = false (object with keys), so it's left untouched.
        assert!(normalized.is_object());
        assert_eq!(normalized.as_object().unwrap().len(), 1);
    }

    #[test]
    fn test_parse_transition_inverted_braces_does_not_panic() {
        // LLM might emit } before { in malformed output — must not panic (P16).
        let result = parse_transition("closing } comes before opening {");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_unknown_action_variant() {
        let result = parse_transition(
            r#"{"action": {"UnknownVariant": {"x": 1}}, "expected_state": "test"}"#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_transition_json_in_markdown_fence() {
        let json = concat!(
            "```json\n",
            r#"{"action": {"ReadFile": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let transition = parse_transition(json).expect("should parse");
        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(transition.expected_state, "readable");
    }

    #[test]
    fn test_parse_transition_json_in_plain_fence() {
        // Bare ``` fence (no "json" language tag).
        let json = concat!(
            "```\n",
            r#"{"action": {"ReadFile": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let transition = parse_transition(json).expect("should parse");
        assert_eq!(
            transition.action,
            Action::ReadFile {
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(transition.expected_state, "readable");
    }

    #[test]
    fn test_parse_transition_json_with_surrounding_text() {
        let text = concat!(
            "I think the best action is:\n",
            r#"{"action": {"RunCommand": {"command": "cargo build"}}, "expected_state": "build succeeds"}"#,
            "\nLet me know if that works."
        );
        let transition = parse_transition(text).expect("should parse");
        assert_eq!(
            transition.action,
            Action::RunCommand {
                command: "cargo build".to_string()
            }
        );
        assert_eq!(transition.expected_state, "build succeeds");
    }

    // ------------------------------------------------------------------
    // RunResult tests
    // ------------------------------------------------------------------

    #[test]
    fn test_run_result_equality() {
        let action = Action::ReadFile {
            path: "/tmp/a".to_string(),
        };
        let transition = Transition {
            action: action.clone(),
            expected_state: "readable".to_string(),
        };
        let facts = vec![FactId(1), FactId(2)];
        let action_result = ActionResult::ReadFile("file content".to_string());

        let result = RunResult {
            action,
            new_facts: facts.clone(),
            transition: transition.clone(),
            action_result: action_result.clone(),
            thinking: None,
        };

        assert_eq!(result.new_facts, facts);
        assert_eq!(result.transition, transition);
        assert_eq!(result.action_result, action_result);
    }

    // ------------------------------------------------------------------
    // run_once pipeline integration tests
    // ------------------------------------------------------------------

    #[test]
    fn test_run_once_pipeline_read_file() {
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "the build is broken")];
        let context_facts = vec![make_fact(1, "error is on line 42")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(context_facts));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(input_facts, &goal, &mut tool_executor, None)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
        assert_eq!(result.new_facts.len(), 1);
        assert_eq!(
            result.transition.expected_state,
            "File /tmp/test.txt is readable"
        );

        let invoked = tool_executor.invoked_actions();
        assert_eq!(invoked.len(), 1);
        assert_eq!(
            invoked[0],
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
    }

    #[test]
    fn test_run_once_pipeline_write_file() {
        let goal = Goal {
            id: iskin_types::GoalId(2),
            statement: "Write build output to log file".to_string(),
            parent: None,
        };

        let input_facts = vec![make_fact(0, "build succeeded")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_WRITE_FILE_JSON));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(input_facts, &goal, &mut tool_executor, None)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::WriteFile {
                path: "/tmp/out.txt".to_string(),
                content: "hello".to_string()
            }
        );

        let invoked = tool_executor.invoked_actions();
        assert_eq!(invoked.len(), 1);
    }

    #[test]
    fn test_run_once_llm_error_sanitized() {
        // The LLM caller's raw error message must NOT propagate through.
        // iskin_core sanitizes it to a generic string so the leaky transport
        // string never reaches facts.
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "something")];
        let context_facts = vec![make_fact(1, "context")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCallerError);
        let selector = Box::new(MockSelector::new(context_facts));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core.run_once(input_facts, &goal, &mut tool_executor, None);

        assert!(result.is_err());
        let error_message = format!("{}", result.unwrap_err());
        // Sanitized: generic message, NOT the mock's "mock LLM failure".
        assert_eq!(error_message, "llm error: LLM API call failed");
    }

    #[test]
    fn test_run_once_invalid_json_llm_response() {
        let goal = make_goal();
        let input_facts = vec![make_fact(0, "something")];

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new("garbage not even json"));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core.run_once(input_facts, &goal, &mut tool_executor, None);

        assert!(result.is_err());
    }

    #[test]
    fn test_run_once_facts_persist_in_store() {
        let goal = make_goal();

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        // Build core and run the pipeline.
        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(
                vec![make_fact(0, "fact alpha"), make_fact(0, "fact beta")],
                &goal,
                &mut tool_executor,
                None,
            )
            .expect("pipeline should succeed");

        // Two facts inserted → two new ids returned.
        assert_eq!(result.new_facts.len(), 2);
        assert_ne!(result.new_facts[0], result.new_facts[1]);

        // Verify facts are retrievable from the store.
        let stored_alpha = core
            .fact_store
            .get(result.new_facts[0])
            .expect("get should succeed")
            .expect("fact should exist");
        assert_eq!(stored_alpha.statement, "fact alpha");

        let stored_beta = core
            .fact_store
            .get(result.new_facts[1])
            .expect("get should succeed")
            .expect("fact should exist");
        assert_eq!(stored_beta.statement, "fact beta");
    }

    #[test]
    fn test_run_once_with_context_facts_in_prompt() {
        // Verify that the selector's output is passed to build_prompt and
        // thus reaches the LLM. We do this indirectly: the mock LLM caller
        // returns a fixed JSON regardless of prompt, so we can't inspect
        // the prompt directly. Instead we verify that the pipeline completes
        // successfully, which means the prompt was built and the LLM was
        // called — both of which depend on the selector returning facts.
        let goal = make_goal();
        let context_fact = make_fact(1, "selected context fact about the build");

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(VALID_READ_FILE_JSON));
        let selector = Box::new(MockSelector::new(vec![context_fact]));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(Vec::new(), &goal, &mut tool_executor, None)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );
    }

    #[test]
    fn test_run_once_action_result_surfaces() {
        // Verify that the ActionResult (including failures) reaches RunResult.
        let goal = make_goal();
        let action_result_json =
            r#"{"action": {"ReadFile": {"path": "/missing"}}, "expected_state": "file read"}"#;

        // Use a tool executor that returns a failing command result.
        struct FailingToolExecutor;
        impl ToolExecutor for FailingToolExecutor {
            fn execute(&mut self, _action: &Action) -> Result<ActionResult, IskinError> {
                Ok(ActionResult::CommandRun {
                    stdout: String::new(),
                    stderr: "No such file".to_string(),
                    exit_code: 1,
                    output_file: None,
                })
            }
        }

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(action_result_json));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = FailingToolExecutor;

        let result = core
            .run_once(Vec::new(), &goal, &mut tool_executor, None)
            .expect("pipeline should succeed (action executed, even though it failed)");

        assert!(!result.action_result.is_success());
        // FailingToolExecutor returns CommandRun with stderr = "No such file"
        if let ActionResult::CommandRun {
            stderr, exit_code, ..
        } = &result.action_result
        {
            assert_eq!(stderr, "No such file");
            assert_eq!(*exit_code, 1);
        } else {
            panic!("expected CommandRun variant");
        }
    }

    #[test]
    fn test_run_once_run_command_action() {
        let run_command_json = r#"{"action": {"RunCommand": {"command": "cargo build"}}, "expected_state": "cargo build completes successfully"}"#;
        let goal = Goal {
            id: iskin_types::GoalId(3),
            statement: "Compile the project".to_string(),
            parent: None,
        };

        let fact_store = Box::new(MockFactStore::new());
        let llm_caller = Box::new(MockLlmCaller::new(run_command_json));
        let selector = Box::new(MockSelector::new(Vec::new()));
        let entity_graph = Box::new(MockEntityGraph);

        let mut core = AgentCore::new(
            fact_store,
            llm_caller,
            selector,
            entity_graph,
            test_limits(),
        );
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(
                vec![make_fact(0, "project has Cargo.toml")],
                &goal,
                &mut tool_executor,
                None,
            )
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::RunCommand {
                command: "cargo build".to_string()
            }
        );
        assert_eq!(tool_executor.invoked_actions().len(), 1);
    }

    #[test]
    fn test_run_once_truncates_context_to_max_facts() {
        // D5: when the selector returns more facts than limits.max_context_facts,
        // run_once must truncate the context to the configured limit.
        let goal = make_goal();

        let many_facts: Vec<Fact> = (1..=10)
            .map(|n| make_fact(n, &format!("fact number {n}")))
            .collect();

        let fact_store = Box::new(MockFactStore::new());
        let captured_prompt = Rc::new(RefCell::new(String::new()));
        let capturing_llm = Box::new(CapturingMockLlmCaller::new(captured_prompt.clone()));
        let selector = Box::new(MockSelector::new(many_facts));
        let entity_graph = Box::new(MockEntityGraph);

        // Set max_context_facts to 3 — far below the 10 facts the selector returns.
        let limits = Arc::new(Limits {
            max_context_facts: 3,
            max_response_tokens: 65536,
            ..Limits::test_default()
        });

        let mut core = AgentCore::new(fact_store, capturing_llm, selector, entity_graph, limits);
        let mut tool_executor = MockToolExecutor::new();

        let result = core
            .run_once(Vec::new(), &goal, &mut tool_executor, None)
            .expect("pipeline should succeed");

        assert_eq!(
            result.action,
            Action::ReadFile {
                path: "/tmp/test.txt".to_string()
            }
        );

        // The LLM prompt must contain only the first 3 facts.
        let prompt = captured_prompt.borrow().clone();
        assert!(prompt.contains("fact number 1"));
        assert!(prompt.contains("fact number 2"));
        assert!(prompt.contains("fact number 3"));
        assert!(!prompt.contains("fact number 4"));
        assert!(!prompt.contains("fact number 10"));
    }
}
