//! Parsing of LLM fact-extraction responses into intermediate structures.
//!
//! This module is the trust boundary for LLM output (P16): raw JSON text
//! comes in, validated `ParsedFact` values come out. No LLM dependency --
//! fully unit-testable in isolation.

use iskin_types::{FactKind, FactSource};
use serde::Deserialize;

/// Error produced when an extraction response cannot be parsed at all.
///
/// Per-fact problems (empty statement, out-of-range confidence) are not
/// errors: those facts are skipped and reported via
/// [`FactExtraction::warnings`].
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("extraction response is not a valid JSON array of facts: {0}")]
    MalformedJson(String),
}

/// A fact as extracted by the LLM, before entity binding and timestamping.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedFact {
    pub statement: String,
    pub kind: FactKind,
    pub source: FactSource,
    pub confidence: f32,
}

/// Result of parsing an extraction response: valid facts plus warnings
/// describing every fact that was skipped during validation.
#[derive(Debug)]
pub struct FactExtraction {
    pub facts: Vec<ParsedFact>,
    pub warnings: Vec<String>,
}

/// Wire format of a single fact in the LLM response. `FactKind` and
/// `FactSource` deserialize from their exact variant names ("World",
/// "UserSaid", ...); any other value is a `ParseError`.
#[derive(Debug, Deserialize)]
struct RawFact {
    statement: String,
    kind: FactKind,
    source: FactSource,
    confidence: f32,
}

/// Parse the LLM fact-extraction response (a JSON array of fact objects).
///
/// Structural problems -- malformed JSON, missing fields, unknown `kind` or
/// `source` values -- fail the whole response with [`ParseError`].
/// Semantic problems in an individual fact -- empty statement, confidence
/// outside `0.0..=1.0` -- skip that fact and add a warning.
pub fn parse_fact_extraction_response(json_text: &str) -> Result<FactExtraction, ParseError> {
    let raw_facts: Vec<RawFact> = serde_json::from_str(json_text)
        .map_err(|json_error| ParseError::MalformedJson(sanitize_error(json_error)))?;

    let mut facts = Vec::with_capacity(raw_facts.len());
    let mut warnings = Vec::new();

    for (fact_index, raw_fact) in raw_facts.into_iter().enumerate() {
        if raw_fact.statement.trim().is_empty() {
            warnings.push(format!("fact #{fact_index} has an empty statement"));
            continue;
        }
        if !(0.0..=1.0).contains(&raw_fact.confidence) {
            warnings.push(format!(
                "fact #{fact_index} (\"{}\") has confidence {} outside 0.0..=1.0",
                raw_fact.statement, raw_fact.confidence
            ));
            continue;
        }
        facts.push(ParsedFact {
            statement: raw_fact.statement,
            kind: raw_fact.kind,
            source: raw_fact.source,
            confidence: raw_fact.confidence,
        });
    }

    Ok(FactExtraction { facts, warnings })
}

/// Render a `serde_json` error without echoing LLM-supplied content.
///
/// Data-category errors embed fragments of the input (variant names,
/// raw values). Those are replaced with a generic schema-mismatch
/// message, because error strings flow into facts and future prompts.
/// Syntax and EOF errors are safe to surface as-is.
fn sanitize_error(error: serde_json::Error) -> String {
    match error.classify() {
        serde_json::error::Category::Data => "value does not match the expected schema".to_string(),
        // Syntax, EOF, and I/O errors only describe input positions;
        // they are safe to surface as-is.
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_valid_facts() {
        let json_text = r#"[
            {
                "statement": "Nikita lives in Saint Petersburg",
                "kind": "World",
                "source": "UserSaid",
                "confidence": 1.0
            },
            {
                "statement": "The last build failed on a missing import",
                "kind": "Experience",
                "source": "ToolReturned",
                "confidence": 0.9
            }
        ]"#;

        let extraction = parse_fact_extraction_response(json_text).expect("valid JSON must parse");

        assert!(extraction.warnings.is_empty());
        assert_eq!(
            extraction.facts,
            vec![
                ParsedFact {
                    statement: "Nikita lives in Saint Petersburg".to_string(),
                    kind: FactKind::World,
                    source: FactSource::UserSaid,
                    confidence: 1.0,
                },
                ParsedFact {
                    statement: "The last build failed on a missing import".to_string(),
                    kind: FactKind::Experience,
                    source: FactSource::ToolReturned,
                    confidence: 0.9,
                },
            ]
        );
    }

    #[test]
    fn test_parse_empty_array() {
        let extraction = parse_fact_extraction_response("[]").expect("empty array must parse");

        assert!(extraction.facts.is_empty());
        assert!(extraction.warnings.is_empty());
    }

    #[test]
    fn test_parse_malformed_json() {
        let parse_result = parse_fact_extraction_response("this is not JSON at all");

        assert!(matches!(parse_result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_parse_non_array_json() {
        let parse_result = parse_fact_extraction_response(r#"{"statement": "not an array"}"#);

        assert!(matches!(parse_result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_parse_missing_statement() {
        let json_text = r#"[{"kind": "World", "source": "UserSaid", "confidence": 1.0}]"#;

        let parse_result = parse_fact_extraction_response(json_text);

        assert!(matches!(parse_result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_parse_empty_statement_is_skipped_with_warning() {
        let json_text = r#"[
            {"statement": "   ", "kind": "World", "source": "UserSaid", "confidence": 1.0},
            {"statement": "A valid fact", "kind": "World", "source": "UserSaid", "confidence": 0.8}
        ]"#;

        let extraction = parse_fact_extraction_response(json_text).expect("array must parse");

        assert_eq!(extraction.facts.len(), 1);
        assert_eq!(extraction.facts[0].statement, "A valid fact");
        assert_eq!(extraction.warnings.len(), 1);
        assert!(extraction.warnings[0].contains("empty statement"));
    }

    #[test]
    fn test_parse_invalid_confidence_is_skipped_with_warning() {
        let json_text = r#"[
            {"statement": "Too confident", "kind": "Belief", "source": "LlmInferred", "confidence": 1.5},
            {"statement": "Negative confidence", "kind": "Belief", "source": "LlmInferred", "confidence": -0.1},
            {"statement": "A valid fact", "kind": "Belief", "source": "LlmInferred", "confidence": 0.5}
        ]"#;

        let extraction = parse_fact_extraction_response(json_text).expect("array must parse");

        assert_eq!(extraction.facts.len(), 1);
        assert_eq!(extraction.facts[0].statement, "A valid fact");
        assert_eq!(extraction.warnings.len(), 2);
        assert!(extraction.warnings[0].contains("1.5"));
        assert!(extraction.warnings[1].contains("-0.1"));
    }

    #[test]
    fn test_parse_unknown_kind() {
        let json_text = r#"[{"statement": "A fact", "kind": "Rumor", "source": "UserSaid", "confidence": 1.0}]"#;

        let parse_result = parse_fact_extraction_response(json_text);

        assert!(matches!(parse_result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_parse_unknown_kind_does_not_leak_llm_text() {
        let json_text = r#"[{"statement": "A fact", "kind": "Rumor", "source": "UserSaid", "confidence": 1.0}]"#;

        let error_message = parse_fact_extraction_response(json_text)
            .expect_err("unknown kind must fail")
            .to_string();
        assert!(!error_message.contains("Rumor"));
    }

    #[test]
    fn test_parse_unknown_source() {
        let json_text = r#"[{"statement": "A fact", "kind": "World", "source": "Telepathy", "confidence": 1.0}]"#;

        let parse_result = parse_fact_extraction_response(json_text);

        assert!(matches!(parse_result, Err(ParseError::MalformedJson(_))));
    }

    #[test]
    fn test_parse_error_message_is_descriptive() {
        let parse_result = parse_fact_extraction_response("not json");

        let error_message = parse_result.expect_err("must be an error").to_string();
        assert!(error_message.starts_with("extraction response is not a valid JSON array"));
    }

    #[test]
    fn test_parse_error_syntax_errors_are_preserved() {
        // Syntax errors only describe positions -- they must still flow
        // through so the caller can see what went wrong structurally.
        let error_message = parse_fact_extraction_response("[invalid")
            .expect_err("syntax error must fail")
            .to_string();
        // Syntax errors mention structural tokens (`key`, `value`,
        // `expected`, `column`, `line`). The generic Data-category
        // placeholder must NOT be present.
        assert!(error_message.starts_with("extraction response is not a valid JSON array"));
        let generic_placeholder = "value does not match the expected schema";
        assert!(
            !error_message.contains(generic_placeholder),
            "syntax error must not be replaced with the generic placeholder"
        );
        // At least one positional/structural token must appear.
        let has_positional = error_message.contains("line")
            || error_message.contains("column")
            || error_message.contains("expected")
            || error_message.contains("key");
        assert!(
            has_positional,
            "syntax error should mention position or structure, got: {error_message}"
        );
    }
}
