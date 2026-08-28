//! Session vocabulary shared with the Web UI transport.
//!
//! See `docs/concepts/session-model.md`.

use serde::{Deserialize, Serialize};

/// Whether a session is currently working or idle.
///
/// Every session is in exactly one of these two states at any given time.
/// Transitions are driven by external events (wake on message) or by the
/// session itself (sleep when work is done).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    /// The session is actively working -- processing an LLM response or a
    /// tool result. It holds an LLM slot and is pushing work forward.
    Running,
    /// The session is idle. Nothing is running. Its transcript is persisted
    /// on disk. It wakes up only when a message is sent to it.
    #[default]
    Idle,
}

// ===== Stream lifecycle events (Web UI live view) =====

/// Live stream lifecycle/progress event, fanned out to WS clients so the
/// Web UI can show every session with thinking blocks and actions in real
/// time.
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
        /// "read", "write", "plan_created", etc.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_event_created_serializes_with_type_tag() {
        let event = StreamEvent::StreamCreated {
            stream_id: "impl_s1".to_string(),
            label: "Write main.rs".to_string(),
            stream_type: "implementation".to_string(),
            state: SessionState::Idle,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "stream_created");
        assert_eq!(json["stream_id"], "impl_s1");
        assert_eq!(json["label"], "Write main.rs");
        assert_eq!(json["stream_type"], "implementation");
        assert_eq!(json["state"], "idle");
    }

    #[test]
    fn stream_event_status_flattens_status_payload() {
        let event = StreamEvent::StreamStatus {
            stream_id: "impl_s1".to_string(),
            status: StreamEventStatus::Completed {
                summary: "3 tests pass".to_string(),
            },
            state: SessionState::Idle,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "stream_status");
        assert_eq!(json["stream_id"], "impl_s1");
        assert_eq!(json["status"], "completed");
        assert_eq!(json["summary"], "3 tests pass");
        assert_eq!(json["state"], "idle");

        let running = StreamEvent::StreamStatus {
            stream_id: "main".to_string(),
            status: StreamEventStatus::Running,
            state: SessionState::Running,
        };
        let json_running: serde_json::Value = serde_json::to_value(&running).unwrap();
        assert_eq!(json_running["status"], "running");
        assert_eq!(json_running["state"], "running");
    }

    #[test]
    fn stream_event_thinking_omits_absent_step() {
        let event = StreamEvent::Thinking {
            stream_id: "main".to_string(),
            content: "planning...".to_string(),
            step: None,
            state: SessionState::Running,
        };
        let json: serde_json::Value = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "thinking");
        assert!(json.get("step").is_none());
        assert_eq!(json["state"], "running");

        let with_step = StreamEvent::Thinking {
            stream_id: "impl_s1".to_string(),
            content: "I should create a test".to_string(),
            step: Some(2),
            state: SessionState::Running,
        };
        let json_with_step: serde_json::Value = serde_json::to_value(&with_step).unwrap();
        assert_eq!(json_with_step["step"], 2);
        assert_eq!(json_with_step["state"], "running");
    }

    #[test]
    fn stream_event_action_roundtrip() {
        let event = StreamEvent::Action {
            stream_id: "impl_s1".to_string(),
            step: 1,
            action_type: "Write".to_string(),
            detail: "src/test.rs".to_string(),
            state: SessionState::Running,
        };
        let json = serde_json::to_string(&event).unwrap();
        let back: StreamEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(event, back);
    }

    #[test]
    fn session_state_serde() {
        for state in [SessionState::Running, SessionState::Idle] {
            let serialized = serde_json::to_string(&state).unwrap();
            let back: SessionState = serde_json::from_str(&serialized).unwrap();
            assert_eq!(state, back);
        }
        assert_eq!(
            serde_json::to_string(&SessionState::Running).unwrap(),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&SessionState::Idle).unwrap(),
            "\"idle\""
        );
    }
}
