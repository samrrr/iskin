//! Stream model — the vocabulary of the three-stream architecture.
//!
//! See `docs/design/stream-model.md`: a Conversation stream talks to the user,
//! a Main stream plans and delegates (never acts), and Impl streams execute
//! single plan steps with pinned context.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Unique identifier for a stream instance.
pub type StreamId = uuid::Uuid;

/// The role of a stream in the IskIn architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// User conversation — receives messages, responds.
    Conversation,
    /// Orchestrator — plans, delegates, never acts.
    Main,
    /// Worker — executes a single plan step with pinned context.
    Impl,
}

/// A message flowing into or out of a stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamMessage {
    pub id: String,
    pub stream_id: StreamId,
    /// Sender label: "user", "main", "impl:<uuid>", etc.
    pub from: String,
    /// Recipient label, same vocabulary as `from`.
    pub to: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

/// A step in a plan — what should be done.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    /// Whether this step can run in parallel with others.
    pub parallelizable: bool,
    /// Files/data to pin in the Impl stream context.
    pub pinned_context: Option<PinnedContext>,
}

/// Context that is pinned at the TOP of an Impl stream's context window.
/// Survives compaction. Cannot be forgotten.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedContext {
    /// File paths to read and pin (relative to workspace root).
    pub files: Vec<String>,
    /// Additional instructions that never leave context.
    pub instructions: String,
    /// Relevant facts from the world model.
    pub facts: Vec<String>,
}

/// A plan — ordered list of steps produced by the Main stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub goal: String,
    pub steps: Vec<PlanStep>,
    pub created_at: DateTime<Utc>,
}

/// Result of a plan step execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum StepResult {
    Success {
        description: String,
        /// Paths/files created by the step.
        artifacts: Vec<String>,
    },
    Failure {
        description: String,
        reason: String,
        recoverable: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_kind_serde() {
        let json = serde_json::to_string(&StreamKind::Conversation).unwrap();
        assert_eq!(json, "\"conversation\"");

        for kind in [StreamKind::Conversation, StreamKind::Main, StreamKind::Impl] {
            let serialized = serde_json::to_string(&kind).unwrap();
            let back: StreamKind = serde_json::from_str(&serialized).unwrap();
            assert_eq!(kind, back);
        }
    }

    #[test]
    fn plan_serde_roundtrip() {
        let plan = Plan {
            id: "p1".into(),
            goal: "test goal".into(),
            steps: vec![PlanStep {
                id: "s1".into(),
                description: "step 1".into(),
                parallelizable: false,
                pinned_context: None,
            }],
            created_at: Utc::now(),
        };
        let json = serde_json::to_string(&plan).unwrap();
        let back: Plan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan.id, back.id);
        assert_eq!(plan.steps.len(), back.steps.len());
    }

    #[test]
    fn pinned_context_serde() {
        let context = PinnedContext {
            files: vec!["src/main.rs".into(), "Cargo.toml".into()],
            instructions: "This is a Rust project".into(),
            facts: vec!["project uses edition 2021".into()],
        };
        let json = serde_json::to_string(&context).unwrap();
        let back: PinnedContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back.files.len(), 2);
    }

    #[test]
    fn step_result_serde() {
        let success = StepResult::Success {
            description: "done".into(),
            artifacts: vec!["out.txt".into()],
        };
        let json = serde_json::to_string(&success).unwrap();
        assert!(json.contains("\"success\""));

        let failure = StepResult::Failure {
            description: "failed".into(),
            reason: "no clang".into(),
            recoverable: true,
        };
        let json = serde_json::to_string(&failure).unwrap();
        assert!(json.contains("\"failure\""));
    }

    #[test]
    fn step_result_serde_roundtrip() {
        let failure = StepResult::Failure {
            description: "failed".into(),
            reason: "no clang".into(),
            recoverable: true,
        };
        let json = serde_json::to_string(&failure).unwrap();
        let back: StepResult = serde_json::from_str(&json).unwrap();
        match back {
            StepResult::Failure {
                reason,
                recoverable,
                ..
            } => {
                assert_eq!(reason, "no clang");
                assert!(recoverable);
            }
            StepResult::Success { .. } => panic!("expected Failure variant"),
        }
    }

    #[test]
    fn stream_message_serde() {
        let message = StreamMessage {
            id: "m1".into(),
            stream_id: uuid::Uuid::new_v4(),
            from: "user".into(),
            to: "main".into(),
            text: "hello".into(),
            timestamp: Utc::now(),
        };
        let json = serde_json::to_string(&message).unwrap();
        let back: StreamMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, message.id);
        assert_eq!(back.text, message.text);
        assert_eq!(back.stream_id, message.stream_id);
    }
}
