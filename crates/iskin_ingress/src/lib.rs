//! iskin_ingress — input to facts (L1).
//!
//! Parses raw input (user messages, tool results, LLM output) into
//! structured facts: statement, epistemic kind, source, confidence.
//! The chat transcript is ephemeral — facts persist in the world model.

mod parse;

use std::time::{SystemTime, UNIX_EPOCH};

use iskin_types::traits::{IskinError, LlmCaller, LlmRequest};
use iskin_types::{EntityId, Fact, FactId, Timestamp};

use crate::parse::{parse_fact_extraction_response, ParsedFact};

/// Instructions for the LLM on how to extract facts. The input message is
/// appended after this header by [`build_extraction_prompt`].
const FACT_EXTRACTION_PROMPT_HEADER: &str = r#"You are a fact extraction engine. Extract every discrete fact from the input message below.

Respond with ONLY a JSON array — no markdown fences, no commentary, no text outside the array. Each element must be an object with exactly these fields:

{
  "statement": "the fact in natural language, third person, self-contained",
  "kind": "World",
  "source": "UserSaid",
  "confidence": 1.0
}

Field rules:
- "statement": one fact per statement, understandable without the original message.
- "kind" must be exactly one of:
  - "World" — stable fact about the world ("Nikita lives in Saint Petersburg")
  - "Experience" — a specific episode or outcome ("the last build failed on a missing import")
  - "ProceduralRule" — a how-to rule ("verify a path exists before reading it")
  - "Belief" — an opinion or judgement that may change with evidence
  - "Observation" — a raw observation not yet consolidated into knowledge
  - "Instruction" — a direct instruction from the user
- "source" must be exactly one of:
  - "UserSaid" — the user stated it directly
  - "LlmInferred" — you inferred it rather than read it
  - "ToolReturned" — it came from a tool result
  - "EnvObserved" — it was observed from the environment
- "confidence": a number between 0.0 and 1.0. Use 1.0 for direct statements, lower values for inferences.

If the message contains no extractable facts, respond with [].

Input message:
"#;

/// Layer 1 of the cognitive architecture: turns raw input messages into
/// structured [`Fact`] values via LLM extraction.
pub struct IngressEngine {
    llm_caller: Box<dyn LlmCaller>,
    default_entities: Vec<EntityId>,
}

impl IngressEngine {
    /// Create a new ingress engine.
    ///
    /// `llm_caller` is used to extract facts from unstructured text.
    /// `default_entities` are bound to every extracted fact (e.g. the user
    /// entity and the current session entity).
    ///
    /// # Panics
    ///
    /// Panics if `default_entities` is empty: a fact without entity bindings
    /// is invisible to the selector (P25), so an engine that produces such
    /// facts is a configuration error caught at construction (P17).
    pub fn new(llm_caller: Box<dyn LlmCaller>, default_entities: Vec<EntityId>) -> Self {
        assert!(
            !default_entities.is_empty(),
            "IngressEngine requires at least one default entity: facts without entity bindings are invisible to the selector"
        );
        Self {
            llm_caller,
            default_entities,
        }
    }

    /// Parse a raw input message into structured facts.
    ///
    /// Uses the LLM to extract statements, epistemic kind, source, and
    /// confidence. Every returned fact is bound to the `default_entities`
    /// provided at construction, carries `FactId(0)` (the store assigns the
    /// real id on insert), and is stamped with the current time.
    ///
    /// An empty (or whitespace-only) message yields an empty vec without
    /// calling the LLM. LLM failures and unparseable responses are returned
    /// as [`IskinError::Llm`]. Individual invalid facts (empty statement,
    /// confidence outside `0.0..=1.0`) are skipped with a logged warning.
    pub fn ingest(&self, message: &str) -> Result<Vec<Fact>, IskinError> {
        let trimmed_message = message.trim();
        if trimmed_message.is_empty() {
            return Ok(Vec::new());
        }

        let request = LlmRequest {
            prompt: build_extraction_prompt(trimmed_message),
        };
        let response = self.llm_caller.call(request)?;

        let extraction = parse_fact_extraction_response(&response.text).map_err(|parse_error| {
            IskinError::Llm(format!(
                "failed to parse extraction response: {parse_error}"
            ))
        })?;
        for warning in &extraction.warnings {
            eprintln!("iskin_ingress: skipped extracted fact: {warning}");
        }

        let recorded_at = current_unix_timestamp();
        let facts = extraction
            .facts
            .into_iter()
            .map(|parsed_fact| self.build_fact(parsed_fact, recorded_at))
            .collect();
        Ok(facts)
    }

    /// Bind a parsed fact to the default entities and stamp it.
    fn build_fact(&self, parsed_fact: ParsedFact, recorded_at: Timestamp) -> Fact {
        Fact {
            // The fact store assigns the real id on insert.
            id: FactId(0),
            kind: parsed_fact.kind,
            source: parsed_fact.source,
            entities: self.default_entities.clone(),
            statement: parsed_fact.statement,
            confidence: parsed_fact.confidence,
            valid_from: None,
            valid_until: None,
            recorded_at,
        }
    }
}

/// Assemble the full extraction prompt: instructions header + input message.
fn build_extraction_prompt(message: &str) -> String {
    format!("{FACT_EXTRACTION_PROMPT_HEADER}{message}")
}

/// Current wall-clock time as a Unix timestamp in seconds.
fn current_unix_timestamp() -> Timestamp {
    let duration_since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        // Fails only if the system clock is set before 1970, which no
        // supported platform allows.
        .expect("system clock is set before the Unix epoch");
    // Seconds since 1970 fit in i64 for the next ~292 billion years.
    duration_since_epoch.as_secs() as Timestamp
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use iskin_types::traits::{LlmCaller, LlmRequest, LlmResponse};
    use iskin_types::{FactKind, FactSource};

    use super::*;

    /// Test double that returns a fixed response and records the prompt.
    struct FixedResponseLlmCaller {
        response_text: String,
        last_prompt: Rc<RefCell<Option<String>>>,
    }

    impl FixedResponseLlmCaller {
        fn new(response_text: &str) -> Self {
            Self {
                response_text: response_text.to_string(),
                last_prompt: Rc::new(RefCell::new(None)),
            }
        }
    }

    impl LlmCaller for FixedResponseLlmCaller {
        fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError> {
            *self.last_prompt.borrow_mut() = Some(request.prompt);
            Ok(LlmResponse {
                text: self.response_text.clone(),
            })
        }
    }

    /// Test double that always fails, and thus also proves the LLM was
    /// called (or not) by whether the error surfaces.
    struct FailingLlmCaller;

    impl LlmCaller for FailingLlmCaller {
        fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Err(IskinError::Llm("connection refused".to_string()))
        }
    }

    const USER_ENTITY: EntityId = EntityId(1);
    const SESSION_ENTITY: EntityId = EntityId(2);

    #[test]
    fn test_ingest_builds_facts_with_default_entities() {
        let llm_response = r#"[
            {"statement": "Nikita lives in Saint Petersburg", "kind": "World", "source": "UserSaid", "confidence": 1.0},
            {"statement": "Nikita probably works in IT", "kind": "Belief", "source": "LlmInferred", "confidence": 0.6}
        ]"#;
        let engine = IngressEngine::new(
            Box::new(FixedResponseLlmCaller::new(llm_response)),
            vec![USER_ENTITY, SESSION_ENTITY],
        );

        let facts = engine
            .ingest("I live in Saint Petersburg")
            .expect("valid response must ingest");

        assert_eq!(facts.len(), 2);

        assert_eq!(facts[0].id, FactId(0));
        assert_eq!(facts[0].kind, FactKind::World);
        assert_eq!(facts[0].source, FactSource::UserSaid);
        assert_eq!(facts[0].entities, vec![USER_ENTITY, SESSION_ENTITY]);
        assert_eq!(facts[0].statement, "Nikita lives in Saint Petersburg");
        assert_eq!(facts[0].confidence, 1.0);
        assert_eq!(facts[0].valid_from, None);
        assert_eq!(facts[0].valid_until, None);
        assert!(facts[0].recorded_at > 0);

        assert_eq!(facts[1].kind, FactKind::Belief);
        assert_eq!(facts[1].source, FactSource::LlmInferred);
        assert_eq!(facts[1].entities, vec![USER_ENTITY, SESSION_ENTITY]);
    }

    #[test]
    fn test_ingest_prompt_contains_message_and_instructions() {
        let caller = FixedResponseLlmCaller::new("[]");
        let last_prompt_handle = Rc::clone(&caller.last_prompt);
        let engine = IngressEngine::new(Box::new(caller), vec![USER_ENTITY]);

        engine
            .ingest("I live in Saint Petersburg")
            .expect("empty extraction must succeed");

        let prompt = last_prompt_handle
            .borrow()
            .clone()
            .expect("LLM must have been called");
        assert!(prompt.contains("I live in Saint Petersburg"));
        assert!(prompt.contains("JSON array"));
        assert!(prompt.contains("\"World\""));
        assert!(prompt.contains("\"UserSaid\""));
    }

    #[test]
    fn test_ingest_empty_message_returns_empty_without_llm_call() {
        // FailingLlmCaller errors on any call, so Ok proves no call happened.
        let engine = IngressEngine::new(Box::new(FailingLlmCaller), vec![USER_ENTITY]);

        let facts = engine
            .ingest("   \n\t  ")
            .expect("empty message must not touch the LLM");

        assert!(facts.is_empty());
    }

    #[test]
    fn test_ingest_propagates_llm_error() {
        let engine = IngressEngine::new(Box::new(FailingLlmCaller), vec![USER_ENTITY]);

        let ingest_result = engine.ingest("some message");

        assert!(matches!(ingest_result, Err(IskinError::Llm(_))));
    }

    #[test]
    fn test_ingest_invalid_json_response_is_llm_error() {
        let engine = IngressEngine::new(
            Box::new(FixedResponseLlmCaller::new("Sure! Here are the facts:")),
            vec![USER_ENTITY],
        );

        let ingest_result = engine.ingest("some message");

        let error_message = ingest_result.expect_err("must be an error").to_string();
        assert!(error_message.contains("failed to parse extraction response"));
    }

    #[test]
    fn test_ingest_skips_invalid_facts_keeps_valid() {
        let llm_response = r#"[
            {"statement": "", "kind": "World", "source": "UserSaid", "confidence": 1.0},
            {"statement": "Overconfident", "kind": "World", "source": "UserSaid", "confidence": 2.0},
            {"statement": "A valid fact", "kind": "Observation", "source": "UserSaid", "confidence": 0.9}
        ]"#;
        let engine = IngressEngine::new(
            Box::new(FixedResponseLlmCaller::new(llm_response)),
            vec![USER_ENTITY],
        );

        let facts = engine.ingest("some message").expect("must ingest");

        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].statement, "A valid fact");
        assert_eq!(facts[0].kind, FactKind::Observation);
    }

    #[test]
    #[should_panic(expected = "at least one default entity")]
    fn test_new_panics_on_empty_default_entities() {
        IngressEngine::new(Box::new(FailingLlmCaller), Vec::new());
    }
}
