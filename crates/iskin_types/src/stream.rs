//! Stream model -- the vocabulary of the three-session architecture.
//!
//! See `docs/design/stream-model.md`: a conversation session talks to the user,
//! a main session plans and delegates (never acts), and implementation sessions execute
//! single plan steps with pinned context.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Unique identifier for a stream instance.
pub type StreamId = uuid::Uuid;

/// The role of a session in the IskIn architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// User conversation -- receives messages, responds.
    Conversation,
    /// Orchestrator -- plans, delegates, never acts.
    MainSession,
    /// Worker -- executes a single plan step with pinned context.
    Implementation,
}

/// Whether a stream is currently working or idle (stream-lifecycle.md).
///
/// Every stream is in exactly one of these two states at any given time.
/// Transitions are driven by external events (wake on message) or by the
/// stream itself (sleep when work is done).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    /// The stream is currently working -- waiting for an LLM response or a
    /// tool result. It holds an LLM slot and is pushing work forward.
    Active,
    /// The stream is idle. Nothing is running. Its transcript is persisted
    /// on disk. It wakes up only when another stream sends it a message.
    Passive,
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
    /// The plan or a leaf needs user input before proceeding (M2.7).
    /// Conversation formats this as a question to the user.
    Escalated {
        description: String,
        question: String,
        /// When set, the session state was saved and can be resumed
        /// with this id. Main passes this to the next ImplementationJob
        /// so the new worker inherits the old transcript (M3.6).
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    /// One step completed successfully but more work remains.
    /// The orchestrator should call run_one_step() again.
    /// Never serialized -- internal to the orchestrator loop.
    #[serde(skip)]
    Continue,
}

// ===== Stream lifecycle events (Web UI live view) =====

/// Live stream lifecycle/progress event, fanned out to WS clients so the
/// Web UI can show every stream (Conversation, MainSession, Implementation) with thinking
/// blocks and actions in real time.
///
/// Serialized with a `type` tag so it shares the WS envelope namespace
/// with `message` / `history` / `error` frames; clients that do not know
/// these types simply ignore them (backward compatible).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// A new stream came into existence.
    StreamCreated {
        stream_id: String,
        label: String,
        /// "conversation" | "main_session" | "implementation".
        stream_type: String,
        /// Initial state of the new stream.
        state: SessionState,
    },
    /// A stream changed status (running, completed, failed, escalated).
    StreamStatus {
        stream_id: String,
        #[serde(flatten)]
        status: StreamEventStatus,
        /// Current state of the stream after this status change.
        state: SessionState,
    },
    /// Reasoning/thinking text produced within a stream.
    Thinking {
        stream_id: String,
        content: String,
        /// Step number within an implementation session, when applicable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<usize>,
        /// State of the stream while producing this thinking.
        state: SessionState,
    },
    /// An executed action within a stream.
    Action {
        stream_id: String,
        step: usize,
        /// "read", "write", "report_to_main", "plan_created", etc.
        action_type: String,
        /// File path, command, summary, etc.
        detail: String,
        /// State of the stream while executing this action.
        state: SessionState,
    },
}

/// Status payload of a [`StreamEvent::StreamStatus`] frame. Flattened into
/// the envelope: `{"type":"stream_status","stream_id":...,"status":"completed","summary":...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum StreamEventStatus {
    Created,
    Running,
    Waiting,
    Completed { summary: String },
    Failed { reason: String },
    Escalated { question: String },
}

/// A message from the user entering the system through the HTTP API.
///
/// Contract type on the boundary between the HTTP transport (`iskin`
/// binary) and the stream orchestrator (`iskin_core`). The binary owns the
/// channels; the orchestrator consumes inbound messages and produces
/// [`OutboundAgentMessage`] responses. See `docs/design/api-contract.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundUserMessage {
    /// Unique message id, generated by the HTTP layer (`msg_<uuid>`).
    pub id: String,
    /// Target session id. Message is delivered to this session's inbox.
    pub session_id: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

// ===== M3 Two-Stage Decomposer types =====

/// Rating on a single assessment axis: clarity, completeness, correctness,
/// consistency, or actionability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssessmentAxis {
    pub level: AssessmentLevel,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_nullable_string"
    )]
    pub comment: Option<String>,
}

/// Gradation for a single assessment axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssessmentLevel {
    None,
    Low,
    Medium,
    High,
}

/// Five-axis assessment of a user message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assessment {
    pub clarity: AssessmentAxis,
    pub completeness: AssessmentAxis,
    pub correctness: AssessmentAxis,
    pub consistency: AssessmentAxis,
    pub actionability: AssessmentAxis,
}

/// Full output of Stage 1: the five-axis assessment plus an overall verdict
/// and a restated goal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssessmentResult {
    pub assessment: Assessment,
    pub overall: String,
    pub restated_goal: String,
}

/// Deserializes nullable JSON values into `Option<String>`.
/// The LLM may emit `"comment": null` or omit the field; both become `None`.
fn deserialize_nullable_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

// ===== Intent decomposition =====

/// A structured intent extracted from a raw user message by the
/// IntentDecomposer (M2.6) or TwoStageDecomposer (M3). Carries the
/// cleaned-up goal, explicit constraints, and any entity references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecomposedIntent {
    /// Clear restated goal, suitable for the planner.
    pub goal: String,
    /// Explicit constraints the user stated (language, files, style, deadlines).
    pub constraints: Vec<String>,
    /// Entities referenced in the user message (P25).
    /// M2.6: populated by the caller; the LLM only extracts text-level intent.
    pub entities: Vec<crate::EntityId>,
    /// When `Some`, the decomposer could not resolve an ambiguity but
    /// forwarded as-is.
    /// The string describes what remains unclear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clarification_needed: Option<String>,
}

/// A response from the system to the user, leaving through the HTTP API.
///
/// Counterpart of [`InboundUserMessage`]; see `docs/design/api-contract.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundAgentMessage {
    /// Unique message id, generated by the producer (`resp_<uuid>`).
    pub id: String,
    pub text: String,
    pub timestamp: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_kind_serde() {
        let json = serde_json::to_string(&StreamKind::Conversation).unwrap();
        assert_eq!(json, "\"conversation\"");

        for kind in [
            StreamKind::Conversation,
            StreamKind::MainSession,
            StreamKind::Implementation,
        ] {
            let serialized = serde_json::to_string(&kind).unwrap();
            let back: StreamKind = serde_json::from_str(&serialized).unwrap();
            assert_eq!(kind, back);
        }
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
            StepResult::Escalated { .. } => panic!("expected Failure variant"),
            StepResult::Success { .. } => panic!("expected Failure variant"),
            StepResult::Continue => panic!("expected Failure variant"),
        }
    }

    #[test]
    fn step_result_escalated_serde_roundtrip() {
        let escalated = StepResult::Escalated {
            description: "needs credentials".into(),
            question: "Which API key should I use?".into(),
            session_id: None,
        };
        let json = serde_json::to_string(&escalated).unwrap();
        assert!(json.contains("\"escalated\""), "got: {json}");
        let back: StepResult = serde_json::from_str(&json).unwrap();
        match back {
            StepResult::Escalated {
                description,
                question,
                session_id: _,
            } => {
                assert_eq!(description, "needs credentials");
                assert_eq!(question, "Which API key should I use?");
            }
            other => panic!("expected Escalated variant, got {other:?}"),
        }
    }

    #[test]
    fn assessment_level_serde_roundtrip() {
        let levels = [
            (AssessmentLevel::None, "none"),
            (AssessmentLevel::Low, "low"),
            (AssessmentLevel::Medium, "medium"),
            (AssessmentLevel::High, "high"),
        ];
        for (level, expected_json) in levels {
            let json = serde_json::to_string(&level).unwrap();
            assert_eq!(json, format!("\"{expected_json}\""));
            let back: AssessmentLevel = serde_json::from_str(&json).unwrap();
            assert_eq!(level, back);
        }
    }

    #[test]
    fn assessment_result_serde_roundtrip() {
        let json = r#"{
            "assessment": {
                "clarity": { "level": "medium", "comment": "mostly clear" },
                "completeness": { "level": "low", "comment": "missing file name" },
                "correctness": { "level": "none" },
                "consistency": { "level": "none" },
                "actionability": { "level": "medium", "comment": "needs more detail" }
            },
            "overall": "unclear",
            "restated_goal": "Fix the build error"
        }"#;

        let result: AssessmentResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.overall, "unclear");
        assert_eq!(result.restated_goal, "Fix the build error");
        assert_eq!(result.assessment.clarity.level, AssessmentLevel::Medium);
        assert_eq!(
            result.assessment.clarity.comment.as_deref(),
            Some("mostly clear")
        );
        assert_eq!(result.assessment.completeness.level, AssessmentLevel::Low);
        assert_eq!(result.assessment.correctness.level, AssessmentLevel::None);
        assert!(result.assessment.correctness.comment.is_none());
        assert_eq!(result.assessment.consistency.level, AssessmentLevel::None);
        assert_eq!(
            result.assessment.actionability.level,
            AssessmentLevel::Medium
        );

        let back_json = serde_json::to_string(&result).unwrap();
        let back: AssessmentResult = serde_json::from_str(&back_json).unwrap();
        assert_eq!(back.overall, "unclear");
        assert_eq!(back.assessment.clarity.level, AssessmentLevel::Medium);
    }

    #[test]
    fn assessment_axis_null_comment_deserialized_as_none() {
        let json = r#"{"level": "high", "comment": null}"#;
        let axis: AssessmentAxis = serde_json::from_str(json).unwrap();
        assert_eq!(axis.level, AssessmentLevel::High);
        assert!(axis.comment.is_none());
    }

    #[test]
    fn decomposed_intent_clarification_needed_defaults_to_none() {
        let json = r#"{"goal": "do something", "constraints": [], "entities": []}"#;
        let intent: DecomposedIntent = serde_json::from_str(json).unwrap();
        assert_eq!(intent.goal, "do something");
        assert!(intent.clarification_needed.is_none());
    }

    #[test]
    fn stream_event_created_serializes_with_type_tag() {
        let event = StreamEvent::StreamCreated {
            stream_id: "impl_s1".to_string(),
            label: "Write main.rs".to_string(),
            stream_type: "implementation".to_string(),
            state: SessionState::Passive,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "stream_created");
        assert_eq!(json["stream_id"], "impl_s1");
        assert_eq!(json["label"], "Write main.rs");
        assert_eq!(json["stream_type"], "implementation");
        assert_eq!(json["state"], "passive");
    }

    #[test]
    fn stream_event_status_flattens_status_payload() {
        let event = StreamEvent::StreamStatus {
            stream_id: "impl_s1".to_string(),
            status: StreamEventStatus::Completed {
                summary: "3 tests pass".to_string(),
            },
            state: SessionState::Passive,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "stream_status");
        assert_eq!(json["stream_id"], "impl_s1");
        assert_eq!(json["status"], "completed");
        assert_eq!(json["summary"], "3 tests pass");
        assert_eq!(json["state"], "passive");

        let running = StreamEvent::StreamStatus {
            stream_id: "main".to_string(),
            status: StreamEventStatus::Running,
            state: SessionState::Active,
        };
        let json: serde_json::Value = serde_json::to_value(&running).unwrap();
        assert_eq!(json["status"], "running");
        assert_eq!(json["state"], "active");
    }

    #[test]
    fn stream_event_thinking_omits_absent_step() {
        let event = StreamEvent::Thinking {
            stream_id: "main".to_string(),
            content: "planning...".to_string(),
            step: None,
            state: SessionState::Active,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "thinking");
        assert!(json.get("step").is_none());
        assert_eq!(json["state"], "active");

        let with_step = StreamEvent::Thinking {
            stream_id: "impl_s1".to_string(),
            content: "I should create a test".to_string(),
            step: Some(2),
            state: SessionState::Active,
        };
        let json: serde_json::Value = serde_json::to_value(&with_step).unwrap();
        assert_eq!(json["step"], 2);
        assert_eq!(json["state"], "active");
    }

    #[test]
    fn stream_event_action_roundtrip() {
        let event = StreamEvent::Action {
            stream_id: "impl_s1".to_string(),
            step: 1,
            action_type: "Write".to_string(),
            detail: "src/test.rs".to_string(),
            state: SessionState::Active,
        };
        let json = serde_json::to_string(&event).unwrap();
        let back: StreamEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(event, back);
    }

    #[test]
    fn session_state_serde() {
        for state in [SessionState::Active, SessionState::Passive] {
            let serialized = serde_json::to_string(&state).unwrap();
            let back: SessionState = serde_json::from_str(&serialized).unwrap();
            assert_eq!(state, back);
        }
        assert_eq!(
            serde_json::to_string(&SessionState::Active).unwrap(),
            "\"active\""
        );
        assert_eq!(
            serde_json::to_string(&SessionState::Passive).unwrap(),
            "\"passive\""
        );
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
