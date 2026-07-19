//! iskin_recorder — memory write path (L7).
//!
//! After every action+result pair decides: is anything worth remembering?
//! Classifies (world fact / experience / procedural rule / belief) and
//! writes to iskin_memory. Routine actions are discarded.
//!
//! For milestone 1, classification uses simple rules — no LLM call.
//! Each observation is inspected and either recorded as a structured fact
//! or discarded.

use std::time::{SystemTime, UNIX_EPOCH};

use iskin_types::action::{Action, ActionResult};
use iskin_types::fact::{Fact, FactId, FactKind, FactSource};
use iskin_types::traits::{FactStore, IskinError};
use iskin_types::{EntityId, Timestamp};

/// Output length threshold in chars — results longer than this are
/// worth recording as observations.
const SIGNIFICANT_OUTPUT_THRESHOLD: usize = 100;

/// Confidence for directly observed facts (tool returned the result).
const DIRECT_OBSERVATION_CONFIDENCE: f32 = 1.0;

/// Confidence for inferred procedural rules (pattern recognized by the
/// rules engine, not yet confirmed through repeated observation).
const INFERRED_RULE_CONFIDENCE: f32 = 0.7;

/// Memory write path: after each action+result pair decides whether
/// anything is worth remembering long-term and writes it to the fact store.
/// Routine actions are discarded — the agent doesn't remember every
/// keystroke.
pub struct MemoryRecorder {
    /// Confidence threshold: facts with confidence below this are discarded
    /// before recording. Direct observations are 1.0, inferred patterns are
    /// 0.7 — raising this above 0.7 will suppress unconfirmed pattern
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
    pub fn record(
        &self,
        action: &Action,
        result: &ActionResult,
        entities: &[EntityId],
        fact_store: &mut dyn FactStore,
    ) -> Result<Vec<FactId>, IskinError> {
        let mut recorded_ids: Vec<FactId> = Vec::new();
        let now = current_timestamp();

        if !result.is_success() {
            // Condition 1: result is an error → Experience fact.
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
                let inserted_id = fact_store.insert(experience_fact)?;
                recorded_ids.push(inserted_id);
            }

            // Condition 3: action failed → ProceduralRule hint.
            // Future versions will do pattern recognition across multiple
            // failures to produce more specific rules (e.g. "before reading
            // a file, verify it exists"). For now, every failure generates a
            // low-confidence hint that can be reinforced by repeated use.
            let rule_statement = format!(
                "Action `{}` produced an error — verify preconditions before retrying",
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
                let inserted_id = fact_store.insert(rule_fact)?;
                recorded_ids.push(inserted_id);
            }
        } else if result.summary().len() > SIGNIFICANT_OUTPUT_THRESHOLD {
            // Condition 2: result produced significant output → Observation.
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
                let inserted_id = fact_store.insert(observation_fact)?;
                recorded_ids.push(inserted_id);
            }
        }

        Ok(recorded_ids)
    }

    /// Construct a fact with a temporary id of 0. The `FactStore::insert`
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
        .expect("system clock is before Unix epoch — impossible on any real system")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal in-memory FactStore for tests: Vec-backed, auto-increments
    /// FactIds.
    struct TestFactStore {
        facts: Vec<Fact>,
        next_id: u64,
    }

    impl TestFactStore {
        fn new() -> Self {
            TestFactStore {
                facts: Vec::new(),
                next_id: 1,
            }
        }
    }

    impl FactStore for TestFactStore {
        fn insert(&mut self, mut fact: Fact) -> Result<FactId, IskinError> {
            let assigned_id = FactId(self.next_id);
            self.next_id += 1;
            fact.id = assigned_id;
            self.facts.push(fact);
            Ok(assigned_id)
        }

        fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
            Ok(self.facts.iter().find(|fact| fact.id == id).cloned())
        }

        fn all(&self) -> Result<Vec<Fact>, IskinError> {
            Ok(self.facts.clone())
        }

        fn touch(&mut self, id: FactId) -> Result<(), IskinError> {
            if let Some(fact) = self.facts.iter_mut().find(|f| f.id == id) {
                fact.access_count = fact.access_count.saturating_add(1);
            }
            Ok(())
        }
    }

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
        let mut store = TestFactStore::new();
        let action = Action::Read {
            path: "/nonexistent".to_string(),
            offset: None,
            limit: None,
        };
        let result = error_result("No such file");

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        // Failed action produces 2 facts: Experience + ProceduralRule.
        assert_eq!(recorded_ids.len(), 2);

        let stored_facts = store.all().expect("all must succeed");
        assert_eq!(stored_facts.len(), 2);

        // First fact should be the Experience.
        let experience_fact = stored_facts
            .iter()
            .find(|fact| matches!(fact.kind, FactKind::Experience))
            .expect("an Experience fact must be stored");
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
        let mut store = TestFactStore::new();
        let action = Action::Read {
            path: "/tmp/empty.txt".to_string(),
            offset: None,
            limit: None,
        };
        let result = success_result("");

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        // Empty successful output is routine — nothing to record.
        assert!(recorded_ids.is_empty());
        assert!(store.all().expect("all must succeed").is_empty());
    }

    #[test]
    fn test_large_output_creates_observation() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::Read {
            path: "Cargo.toml".to_string(),
            offset: None,
            limit: None,
        };
        let large_output = "x".repeat(200);
        let result = success_result(&large_output);

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        assert_eq!(recorded_ids.len(), 1);
        let stored_facts = store.all().expect("all must succeed");
        assert_eq!(stored_facts.len(), 1);
        assert!(matches!(stored_facts[0].kind, FactKind::Observation));
        assert!(stored_facts[0].statement.contains("200 chars"));
        assert_eq!(stored_facts[0].confidence, 1.0);
        assert_eq!(stored_facts[0].entities, test_entities());
    }

    #[test]
    fn test_below_confidence_threshold_discarded() {
        // min_confidence = 0.8: direct observations (1.0) pass,
        // inferred rules (0.7) are discarded.
        let recorder = MemoryRecorder {
            min_confidence: 0.8,
        };
        let mut store = TestFactStore::new();
        let action = Action::RunCommand {
            command: "nonexistent-cmd".to_string(),
            cwd: None,
        };
        let result = error_result("command not found");

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        // Only the Experience (1.0) passes the threshold.
        // ProceduralRule (0.7) is discarded.
        assert_eq!(recorded_ids.len(), 1);
        let stored_facts = store.all().expect("all must succeed");
        assert_eq!(stored_facts.len(), 1);
        assert!(matches!(stored_facts[0].kind, FactKind::Experience));
    }

    #[test]
    fn test_entity_binding() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let entities = vec![EntityId(42)];
        let action = Action::Read {
            path: "config.yaml".to_string(),
            offset: None,
            limit: None,
        };
        let large_output = "x".repeat(150);
        let result = success_result(&large_output);

        let recorded_ids = recorder
            .record(&action, &result, &entities, &mut store)
            .expect("record must succeed");

        assert_eq!(recorded_ids.len(), 1);
        let stored_facts = store.all().expect("all must succeed");
        assert_eq!(stored_facts[0].entities, entities);
    }

    #[test]
    fn test_multiple_facts_from_one_action() {
        // Failed action triggers both Experience (1.0) and ProceduralRule (0.7).
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::Write {
            path: "/readonly/dir/file.txt".to_string(),
            content: "data".to_string(),
            overwrite: None,
        };
        let result = error_result("Permission denied");

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        assert_eq!(recorded_ids.len(), 2);
        let stored_facts = store.all().expect("all must succeed");
        assert_eq!(stored_facts.len(), 2);

        let kinds: Vec<FactKind> = stored_facts.iter().map(|fact| fact.kind).collect();
        assert!(kinds.contains(&FactKind::Experience));
        assert!(kinds.contains(&FactKind::ProceduralRule));

        // Both facts should reference the same entities.
        for fact in &stored_facts {
            assert_eq!(fact.entities, test_entities());
        }

        // Both should have non-zero ids assigned by the store.
        let ids: Vec<u64> = stored_facts.iter().map(|fact| fact.id.0).collect();
        assert_ne!(ids[0], 0);
        assert_ne!(ids[1], 0);
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn test_small_successful_output_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::RunCommand {
            command: "echo ok".to_string(),
            cwd: None,
        };
        let result = success_result("ok");

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        assert!(recorded_ids.is_empty());
        assert!(store.all().expect("all must succeed").is_empty());
    }

    #[test]
    fn test_output_exactly_at_threshold_discarded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::Read {
            path: "medium.txt".to_string(),
            offset: None,
            limit: None,
        };
        // Exactly 100 chars — not above the threshold.
        let output = "x".repeat(100);
        let result = success_result(&output);

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        assert!(recorded_ids.is_empty());
    }

    #[test]
    fn test_output_just_above_threshold_recorded() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::Read {
            path: "large.txt".to_string(),
            offset: None,
            limit: None,
        };
        let output = "x".repeat(101);
        let result = success_result(&output);

        let recorded_ids = recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        assert_eq!(recorded_ids.len(), 1);
        let stored_facts = store.all().expect("all must succeed");
        assert!(matches!(stored_facts[0].kind, FactKind::Observation));
        assert!(stored_facts[0].statement.contains("101 chars"));
    }

    #[test]
    fn test_all_facts_have_timestamps_set() {
        let recorder = MemoryRecorder {
            min_confidence: 0.0,
        };
        let mut store = TestFactStore::new();
        let action = Action::RunCommand {
            command: "false".to_string(),
            cwd: None,
        };
        let result = error_result("exit status 1");

        recorder
            .record(&action, &result, &test_entities(), &mut store)
            .expect("record must succeed");

        let stored_facts = store.all().expect("all must succeed");
        for fact in &stored_facts {
            assert!(fact.recorded_at > 0, "recorded_at must be set");
            assert!(fact.valid_from.is_some(), "valid_from must be set");
        }
    }
}
