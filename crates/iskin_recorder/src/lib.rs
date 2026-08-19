//! iskin_recorder -- memory write path (L7).
//!
//! After every action+result pair decides: is anything worth remembering?
//! Classifies (world fact / experience / procedural rule / belief) and
//! writes to iskin_memory. Routine actions are discarded.
//!
//! For milestone 1, classification uses simple rules -- no LLM call.
//! Each observation is inspected and either recorded as a structured fact
//! or discarded.

use std::time::{SystemTime, UNIX_EPOCH};

use iskin_types::action::{Action, ActionResult};
use iskin_types::fact::{Fact, FactId, FactKind, FactSource};

use iskin_logger::ExpectLog;
use iskin_types::{EntityId, Timestamp};

/// Output length threshold in chars -- results longer than this are
/// worth recording as observations.
const SIGNIFICANT_OUTPUT_THRESHOLD: usize = 100;

/// Confidence for directly observed facts (tool returned the result).
const DIRECT_OBSERVATION_CONFIDENCE: f32 = 1.0;

/// Confidence for inferred procedural rules (pattern recognized by the
/// rules engine, not yet confirmed through repeated observation).
const INFERRED_RULE_CONFIDENCE: f32 = 0.7;

/// Memory write path: after each action+result pair decides whether
/// anything is worth remembering long-term and writes it to the fact store.
/// Routine actions are discarded -- the agent doesn't remember every
/// keystroke.
pub struct MemoryRecorder {
    /// Confidence threshold: facts with confidence below this are discarded
    /// before recording. Direct observations are 1.0, inferred patterns are
    /// 0.7 -- raising this above 0.7 will suppress unconfirmed pattern
    /// recognition.
    pub min_confidence: f32,
}

impl MemoryRecorder {
    /// Analyze an action+result pair and record any learnable facts.
    /// Returns the FactIds of facts that were stored.
    ///
    /// Classification rules (V1, no LLM):
    /// - Failed action → Experience fact (confidence 1.0)
    /// - Failed action → ProceduralRule hint (confidence 0.7)
    /// - Successful action with >100 chars output → Observation (confidence 1.0)
    /// - Everything else → discard
    ///
    /// Analyze an action+result pair and decide which facts to record.
    /// Returns the facts that would be stored (does not persist -- caller
    /// handles storage). Superseded by the future ENV model.
    pub fn record(
        &self,
        action: &Action,
        result: &ActionResult,
        entities: &[EntityId],
    ) -> Vec<Fact> {
        let mut recorded: Vec<Fact> = Vec::new();
        let now = current_timestamp();

        if !result.is_success() {
            let experience_statement = format!(
                "Action `{}` failed: {}",
                action_summary(action),
                result.summary()
            );
            if DIRECT_OBSERVATION_CONFIDENCE >= self.min_confidence {
                let experience_fact = self.build_fact(
                    FactKind::Experience,
                    FactSource::ToolReturned,
                    entities,
                    &experience_statement,
                    DIRECT_OBSERVATION_CONFIDENCE,
                    now,
                );
                recorded.push(experience_fact);
            }

            let rule_statement = format!(
                "Action `{}` produced an error -- verify preconditions before retrying",
                action_summary(action)
            );
            if INFERRED_RULE_CONFIDENCE >= self.min_confidence {
                let rule_fact = self.build_fact(
                    FactKind::ProceduralRule,
                    FactSource::LlmInferred,
                    entities,
                    &rule_statement,
                    INFERRED_RULE_CONFIDENCE,
                    now,
                );
                recorded.push(rule_fact);
            }
        } else if result.summary().len() > SIGNIFICANT_OUTPUT_THRESHOLD {
            let statement = format!(
                "{} produced {} chars of output",
                action_summary(action),
                result.summary().len()
            );
            if DIRECT_OBSERVATION_CONFIDENCE >= self.min_confidence {
                let observation_fact = self.build_fact(
                    FactKind::Observation,
                    FactSource::ToolReturned,
                    entities,
                    &statement,
                    DIRECT_OBSERVATION_CONFIDENCE,
                    now,
                );
                recorded.push(observation_fact);
            }
        }

        recorded
    }

    /// Construct a fact with a temporary id of 0. The caller assigns a real id.
    /// call returns the canonical id assigned by the store.
    fn build_fact(
        &self,
        kind: FactKind,
        source: FactSource,
        entities: &[EntityId],
        statement: &str,
        confidence: f32,
        recorded_at: Timestamp,
    ) -> Fact {
        Fact {
            id: FactId(0),
            kind,
            source,
            entities: entities.to_vec(),
            statement: statement.to_string(),
            confidence,
            valid_from: Some(recorded_at),
            valid_until: None,
            recorded_at,
            access_count: 0,
        }
    }
}

/// Human-readable summary of an action for fact statements.
fn action_summary(action: &Action) -> String {
    match action {
        Action::Read { path, .. } => format!("read_file {path}"),
        Action::Write { path, .. } => format!("write_file {path}"),
        Action::Edit { path, .. } => format!("edit {path}"),
        Action::RunCommand { command, .. } => format!("run_command {command}"),
        Action::Delete { path } => format!("delete {path}"),
        Action::ReportToMain {
            kind_or_status,
            text,
        } => format!("report_to_main({kind_or_status}): {text}"),
        Action::SendMessage { target, .. } => format!("send_message to {target}"),
        Action::CreatePlan { goal } => format!("create_plan {goal}"),
        Action::SpawnImpl { goal, .. } => format!("spawn_impl {goal}"),
        Action::Sleep { seconds } => format!("sleep({seconds}s)"),
    }
}

/// Current Unix timestamp in seconds.
fn current_timestamp() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .expect_log("system clock is before Unix epoch -- impossible on any real system")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_entities() -> Vec<EntityId> {
        vec![EntityId(1), EntityId(2)]
    }

    fn success_result(output: &str) -> ActionResult {
        if output.is_empty() {
            ActionResult::Read(String::new())
        } else {
            ActionResult::Read(output.to_string())
        }
    }

    fn error_result(output: &str) -> ActionResult {
        ActionResult::CommandRun {
            stdout: String::new(),
            stderr: output.to_string(),
            exit_code: 1,
            output_file: None,
        }
    }

    #[test]
    fn test_error_result_creates_experience_fact() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Read {
            path: "/nonexistent".to_string(),
            offset: None,
            limit: None,
        };
        let result = error_result("No such file");

        let facts = recorder.record(&action, &result, &test_entities());

        // Failed action produces 2 facts: Experience + ProceduralRule.
        assert_eq!(facts.len(), 2);

        let experience_fact = facts
            .iter()
            .find(|fact| matches!(fact.kind, FactKind::Experience))
            .expect("an Experience fact must be produced");
        assert!(experience_fact.statement.contains("failed"));
        assert!(experience_fact.statement.contains("/nonexistent"));
        assert_eq!(experience_fact.source, FactSource::ToolReturned);
        assert_eq!(experience_fact.confidence, 1.0);
        assert_eq!(experience_fact.entities, test_entities());
    }

    #[test]
    fn test_empty_result_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Read {
            path: "/tmp/empty.txt".to_string(),
            offset: None,
            limit: None,
        };
        let result = success_result("");

        let facts = recorder.record(&action, &result, &test_entities());

        // Empty successful output is routine -- nothing to record.
        assert!(facts.is_empty());
    }

    #[test]
    fn test_large_output_creates_observation() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Read {
            path: "Cargo.toml".to_string(),
            offset: None,
            limit: None,
        };
        let large_output = "x".repeat(200);
        let result = success_result(&large_output);

        let facts = recorder.record(&action, &result, &test_entities());

        assert_eq!(facts.len(), 1);
        assert!(matches!(facts[0].kind, FactKind::Observation));
        assert!(facts[0].statement.contains("200 chars"));
        assert_eq!(facts[0].confidence, 1.0);
        assert_eq!(facts[0].entities, test_entities());
    }

    #[test]
    fn test_below_confidence_threshold_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.8,
        };
        let action = Action::RunCommand {
            command: "nonexistent-cmd".to_string(),
            cwd: None,
        };
        let result = error_result("command not found");

        let facts = recorder.record(&action, &result, &test_entities());

        // Only the Experience (1.0) passes the threshold.
        assert_eq!(facts.len(), 1);
        assert!(matches!(facts[0].kind, FactKind::Experience));
    }

    #[test]
    fn test_entity_binding() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let entities = vec![EntityId(42)];
        let action = Action::Read {
            path: "config.yaml".to_string(),
            offset: None,
            limit: None,
        };
        let large_output = "x".repeat(150);
        let result = success_result(&large_output);

        let facts = recorder.record(&action, &result, &entities);

        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].entities, entities);
    }

    #[test]
    fn test_multiple_facts_from_one_action() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Write {
            path: "/readonly/dir/file.txt".to_string(),
            content: "data".to_string(),
            overwrite: None,
        };
        let result = error_result("Permission denied");

        let facts = recorder.record(&action, &result, &test_entities());

        assert_eq!(facts.len(), 2);

        let kinds: Vec<FactKind> = facts.iter().map(|fact| fact.kind).collect();
        assert!(kinds.contains(&FactKind::Experience));
        assert!(kinds.contains(&FactKind::ProceduralRule));

        for fact in &facts {
            assert_eq!(fact.entities, test_entities());
        }
    }

    #[test]
    fn test_small_successful_output_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::RunCommand {
            command: "echo ok".to_string(),
            cwd: None,
        };
        let result = success_result("ok");

        let facts = recorder.record(&action, &result, &test_entities());

        assert!(facts.is_empty());
    }

    #[test]
    fn test_output_exactly_at_threshold_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Read {
            path: "medium.txt".to_string(),
            offset: None,
            limit: None,
        };
        let output = "x".repeat(100);
        let result = success_result(&output);

        let facts = recorder.record(&action, &result, &test_entities());

        assert!(facts.is_empty());
    }

    #[test]
    fn test_output_just_above_threshold_recorded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::Read {
            path: "large.txt".to_string(),
            offset: None,
            limit: None,
        };
        let output = "x".repeat(101);
        let result = success_result(&output);

        let facts = recorder.record(&action, &result, &test_entities());

        assert_eq!(facts.len(), 1);
        assert!(matches!(facts[0].kind, FactKind::Observation));
        assert!(facts[0].statement.contains("101 chars"));
    }

    #[test]
    fn test_all_facts_have_timestamps_set() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let action = Action::RunCommand {
            command: "false".to_string(),
            cwd: None,
        };
        let result = error_result("exit status 1");

        let facts = recorder.record(&action, &result, &test_entities());

        for fact in &facts {
            assert!(fact.recorded_at > 0, "recorded_at must be set");
            assert!(fact.valid_from.is_some(), "valid_from must be set");
        }
    }
}
