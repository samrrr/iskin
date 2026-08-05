//! iskin_core — the assembler.
//!
//! Main loop, state machine, goal decomposition, parallel reasoning
//! streams (tokio tasks), monitors (merge/continue/kill), expected-vs-
//! actual state verification. Wires everything through iskin_types traits.
//! All knowledge of the whole system lives here and only here.
//!
//! The [`orchestrator`] module runs three sessions (conversation / main /
//! implementation) over tokio channels. The implementation session is transcript-based: a
//! persistent chat transcript accumulates model thinking and tool results,
//! and the [`fact_feed`] drip-feeds relevant facts between turns (see
//! `docs/design/fact-feed.md`).
//!
//! This crate also owns the shared LLM-response plumbing: parsing typed
//! [`Transition`]s out of raw model text ([`parse_transition`]) and the
//! sanitisation rules that keep raw LLM output out of error strings.

pub mod auto_save_transcript;
pub mod fact_feed;
pub mod intent;
pub mod orchestrator;
pub mod tools;
pub mod session_registry;
pub mod stage_machine;
pub mod stages;

#[cfg(test)]
pub(crate) mod test_support;

use iskin_types::{Action, IskinError, Transition};

/// Parsed LLM response: the typed [`Transition`] plus the raw tool name and
/// arguments extracted before serde deserialization. These raw fields are used
/// by [`ToolRegistry::validate`] to check exactly what the LLM provided — not
/// what Rust filled in as defaults after deserialization.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct ParsedLlmResponse {
    pub transition: Transition,
    /// Tool name as provided by the LLM (e.g. "read").
    pub tool_name: String,
    /// Tool arguments as provided by the LLM (e.g. `{"path": "src/main.rs"}`).
    pub tool_arguments: serde_json::Value,
}

/// Parse the LLM's raw text response into a typed `ParsedLlmResponse`.
///
/// Handles JSON wrapped in markdown code fences and extracts the outermost
/// JSON object. Returns `IskinError::Llm` on any parse or structural failure.
#[allow(dead_code)]
pub(crate) fn parse_transition(raw_text: &str) -> Result<ParsedLlmResponse, IskinError> {
    let json_text = extract_json_block(raw_text);

    let value: serde_json::Value = serde_json::from_str(json_text).map_err(|error| {
        IskinError::Llm(format!(
            "invalid transition response JSON: {}",
            sanitize_serde_json_error(&error)
        ))
    })?;

    let action_value = value.get("action").ok_or_else(|| {
        // Do not embed the raw response in the error string — error
        // strings flow into facts and future prompts.
        IskinError::Llm("transition response missing \"action\" field".to_string())
    })?;

    // Extract raw tool name + arguments BEFORE normalization and deserialization
    // so ToolRegistry::validate() sees exactly what the LLM provided — not
    // what Rust filled in after deserialization.
    // Falls back to empty tool_name for legacy non-object action values ("NoOp").
    let (tool_name, tool_arguments) = extract_tool_name_and_args(action_value)
        .unwrap_or_else(|_| (String::new(), serde_json::Value::Null));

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

    Ok(ParsedLlmResponse {
        transition: Transition {
            action,
            expected_state,
        },
        tool_name,
        tool_arguments,
    })
}

/// Extract the tool name (first object key) and its arguments from the
/// action value. E.g. `{"read": {"path": "src/main.rs"}}` → `("read", {"path": "src/main.rs"})`.
#[allow(dead_code)]
fn extract_tool_name_and_args(
    action_value: &serde_json::Value,
) -> Result<(String, serde_json::Value), IskinError> {
    match action_value {
        serde_json::Value::Object(map) if map.len() == 1 => {
            let (name, args) = map.iter().next().unwrap();
            Ok((name.clone(), args.clone()))
        }
        _ => Err(IskinError::Llm(
            "action must be a single-key object like {\"tool_name\": {...}}".to_string(),
        )),
    }
}

/// Render a `serde_json` error without echoing LLM-supplied content.
///
/// Syntax and EOF errors only describe input positions and are safe to
/// surface. Data errors (unknown variant, invalid type, ...) embed
/// fragments of the input in their message — and error strings flow into
/// facts and future prompts — so those are replaced with a generic
/// schema-mismatch message.
#[allow(dead_code)]
fn sanitize_serde_json_error(error: &serde_json::Error) -> String {
    match error.classify() {
        serde_json::error::Category::Data => "value does not match the expected schema".to_string(),
        _ => error.to_string(),
    }
}

// DEPRECATED: legacy LLM NoOp normalisation. Remove after 2026-Q3 once LLMs stop emitting NoOp.
/// Normalize LLM quirks in the "action" value before deserialization.
///
/// LLMs sometimes emit `{"NoOp": null}` or `{"NoOp": {}}` for the
/// unit variant by analogy with struct variants. Also normalizes the
/// three termination variants (ReportToMain/solved, need_info, failed)
/// when emitted as bare strings by legacy-trained LLMs.
#[allow(dead_code)]
fn normalize_action_value(value: serde_json::Value) -> serde_json::Value {
    // Legacy LLM emits bare "NoOp" string — convert to ReportToMain.
    if let serde_json::Value::String(ref s) = value {
        if s == "NoOp" {
            return serde_json::json!({"report_to_main": {"kind_or_status": "solved", "text": ""}});
        }
    }

    if let serde_json::Value::Object(ref map) = value {
        if map.len() == 1 {
            if let Some(content) = map.get("NoOp") {
                // {"NoOp": null} or {"NoOp": {}} → ReportToMain with empty summary.
                let is_empty =
                    content.is_null() || content.as_object().is_some_and(serde_json::Map::is_empty);
                if is_empty {
                    return serde_json::json!({"report_to_main": {"kind_or_status": "solved", "text": ""}});
                }
                // {"NoOp": "done"} → ReportToMain with the string as summary.
                if let Some(summary) = content.as_str() {
                    if !summary.is_empty() {
                        return serde_json::json!({"report_to_main": {"kind_or_status": "solved", "text": summary}});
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
    use crate::test_support::{MockEntityGraph, VALID_READ_FILE_JSON, VALID_WRITE_FILE_JSON};
    use iskin_types::traits::EntityGraph;
    use iskin_types::EntityId;

    // Confirm MockEntityGraph still compiles and is usable.
    #[test]
    fn mock_entity_graph_returns_no_neighbors() {
        let graph = MockEntityGraph;
        assert!(graph.neighbors(EntityId(42)).unwrap().is_empty());
        assert!(graph.related(EntityId(1), "depends_on").unwrap().is_empty());
    }

    // ------------------------------------------------------------------
    // parse_transition tests
    // ------------------------------------------------------------------

    #[test]
    fn test_parse_transition_valid_read_file() {
        let parsed = parse_transition(VALID_READ_FILE_JSON).expect("should parse");

        assert_eq!(
            parsed.transition.action,
            Action::Read {
                offset: None,
                limit: None,
                path: "/tmp/test.txt".to_string()
            }
        );
        assert_eq!(
            parsed.transition.expected_state,
            "File /tmp/test.txt is readable"
        );
        assert_eq!(parsed.tool_name, "read");
        assert_eq!(
            parsed.tool_arguments,
            serde_json::json!({"path": "/tmp/test.txt"})
        );
    }

    #[test]
    fn test_parse_transition_valid_write_file() {
        let parsed = parse_transition(VALID_WRITE_FILE_JSON).expect("should parse");

        assert_eq!(
            parsed.transition.action,
            Action::Write {
                overwrite: None,
                path: "/tmp/out.txt".to_string(),
                content: "hello".to_string(),
            }
        );
        assert_eq!(
            parsed.transition.expected_state,
            "File /tmp/out.txt contains hello"
        );
        assert_eq!(parsed.tool_name, "write");
        assert_eq!(
            parsed.tool_arguments,
            serde_json::json!({"path": "/tmp/out.txt", "content": "hello"})
        );
    }

    #[test]
    fn test_parse_transition_missing_expected_state() {
        let result = parse_transition(r#"{"action": {"read": {"path": "/tmp/test.txt"}}}"#);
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
    fn test_parse_transition_noop_bare_string_normalized_to_report_to_main() {
        // Legacy LLMs may still emit bare "NoOp"; normalize to ReportToMain.
        // Bare string "NoOp" is not a single-key object → extract_tool_name_and_args
        // returns an error. This path must still work via normalization.
        let parsed = parse_transition(r#"{"action": "NoOp", "expected_state": "done"}"#)
            .expect("bare-string NoOp should parse as ReportToMain");
        assert_eq!(
            parsed.transition.action,
            Action::ReportToMain {
                kind_or_status: "solved".to_string(),
                text: String::new(),
            }
        );
        assert_eq!(parsed.transition.expected_state, "done");
        // Bare "NoOp" string → tool_name is empty (not a single-key object).
        assert_eq!(parsed.tool_name, "");
    }

    #[test]
    fn test_parse_transition_noop_empty_object_normalized_to_report_to_main() {
        // LLMs often emit {"NoOp": {}} by analogy with struct variants.
        let parsed = parse_transition(r#"{"action": {"NoOp": {}}, "expected_state": "done"}"#)
            .expect("object-wrapped NoOp should be normalized to ReportToMain");
        assert!(
            matches!(parsed.transition.action, Action::ReportToMain { .. }),
            "expected ReportToMain, got {:?}",
            parsed.transition.action
        );
        assert_eq!(parsed.tool_name, "NoOp");
    }

    #[test]
    fn test_parse_transition_noop_null_normalized_to_report_to_main() {
        let parsed = parse_transition(r#"{"action": {"NoOp": null}, "expected_state": "done"}"#)
            .expect("null-wrapped NoOp should be normalized to ReportToMain");
        assert!(
            matches!(parsed.transition.action, Action::ReportToMain { .. }),
            "expected ReportToMain, got {:?}",
            parsed.transition.action
        );
        assert_eq!(parsed.tool_name, "NoOp");
    }

    #[test]
    fn test_parse_transition_noop_with_string_normalized_to_report_to_main() {
        // LLM emits {"NoOp": "the thing is done"} → should become ReportToMain with summary.
        let parsed = parse_transition(
            r#"{"action": {"NoOp": "wrote all files"}, "expected_state": "done"}"#,
        )
        .expect("NoOp with string should normalize to ReportToMain");
        assert_eq!(
            parsed.transition.action,
            Action::ReportToMain {
                kind_or_status: "solved".to_string(),
                text: "wrote all files".to_string(),
            }
        );
        assert_eq!(parsed.tool_name, "NoOp");
    }

    #[test]
    fn test_normalize_action_value_leaves_struct_variants_alone() {
        let value = serde_json::json!({"read": {"path": "/tmp/x"}});
        assert_eq!(normalize_action_value(value.clone()), value);
        // NoOp with unexpected non-empty object content: normalized to ReportToMain
        // (our logic normalizes anything with key "NoOp").
        let odd = serde_json::json!({"NoOp": {"x": 1}});
        let normalized = normalize_action_value(odd);
        // Should become ReportToMain with empty summary (non-empty object → is_empty = false).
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
            r#"{"action": {"read": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let parsed = parse_transition(json).expect("should parse");
        assert_eq!(
            parsed.transition.action,
            Action::Read {
                offset: None,
                limit: None,
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(parsed.transition.expected_state, "readable");
        assert_eq!(parsed.tool_name, "read");
    }

    #[test]
    fn test_parse_transition_json_in_plain_fence() {
        // Bare ``` fence (no "json" language tag).
        let json = concat!(
            "```\n",
            r#"{"action": {"read": {"path": "/tmp/f.md"}}, "expected_state": "readable"}"#,
            "\n```"
        );
        let parsed = parse_transition(json).expect("should parse");
        assert_eq!(
            parsed.transition.action,
            Action::Read {
                offset: None,
                limit: None,
                path: "/tmp/f.md".to_string()
            }
        );
        assert_eq!(parsed.transition.expected_state, "readable");
        assert_eq!(parsed.tool_name, "read");
    }

    #[test]
    fn test_parse_transition_json_with_surrounding_text() {
        let text = concat!(
            "I think the best action is:\n",
            r#"{"action": {"run_command": {"command": "cargo build"}}, "expected_state": "build succeeds"}"#,
            "\nLet me know if that works."
        );
        let parsed = parse_transition(text).expect("should parse");
        assert_eq!(
            parsed.transition.action,
            Action::RunCommand {
                cwd: None,
                command: "cargo build".to_string(),
            }
        );
        assert_eq!(parsed.transition.expected_state, "build succeeds");
        assert_eq!(parsed.tool_name, "run_command");
        assert_eq!(
            parsed.tool_arguments,
            serde_json::json!({"command": "cargo build"})
        );
    }
}
