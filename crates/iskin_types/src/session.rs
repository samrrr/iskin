//! Session model — persistent, resumable reasoning unit.
//!
//! Replaces the flat `Transcript` with a structured message log where every
//! entry carries a monotonic index, explicit variant, and a rich timestamp.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::SessionState;

// ── ID ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

// ── SessionKind ─────────────────────────────────────────────────────

/// The role of a session — counterpart to `StreamKind` in the old model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    /// User conversation — receives messages, responds.
    Conversation,
    /// Orchestrator — plans, delegates, never acts.
    Main,
    /// Worker — executes a single plan step with pinned context.
    Implementation,
}

// ── Session ─────────────────────────────────────────────────────────

/// A session is the data you send to the LLM, plus its on-disk transcript.
///
/// LLM API call layout:
///   system_prompt → pinned_data → messages
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    pub state: SessionState,

    // ── LLM payload ──
    pub system_prompt: String,
    pub pinned_data: Vec<PinnedData>,
    pub messages: Vec<Message>,

    // ── Persistence ──
    next_message_index: u64,
    transcript_file_index: u64,
}

// ── Message ─────────────────────────────────────────────────────────

/// One entry in a session log — replaces the old `TranscriptEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// Monotonic, unique per-session index (from `next_message_index`).
    pub index: u64,
    pub ts: DateTime<Utc>,
    pub variant: MessageVariant,
}

impl Message {
    pub fn new(index: u64, variant: MessageVariant) -> Self {
        Self {
            index,
            ts: Utc::now(),
            variant,
        }
    }

    /// Render the message for the LLM prompt — role prefix + content.
    pub fn render(&self) -> String {
        let prefix = self.variant.role_prefix();
        let body = self.variant.body();
        format!("{prefix} {body}")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageVariant {
    /// Synthetic system-level message: goal, instructions, internal state.
    System {
        text: String,
    },

    /// User message text.
    User {
        text: String,
    },

    /// Model text response (not thinking).
    Model {
        text: String,
    },

    /// Markdown or plain-text content rendered by a tool (action log, result record).
    Tool {
        text: String,
    },

    /// Synthetic message injected by the system.
    ///
    /// - First message of transcript-000.jsonl: `"session start"`
    /// - First message of transcript-N.jsonl (N > 0): compaction summary
    ///   of everything above the keep limit.
    ///
    /// No special metadata — the transcript file index IS the compaction marker.
    Compaction {
        text: String,
    },

    /// One or more facts injected by the memory layer (selector).
    /// Batched into one message so the transcript doesn't blow up with
    /// individual fact-insertion noise.
    Facts {
        items: Vec<FactItem>,
    },

    /// Model's chain-of-thought / reasoning.
    Thinking {
        text: String,
    },

    /// Model requested a tool.
    ToolCall {
        tool: String,
        arguments: serde_json::Value,
    },

    /// Result of a tool execution — ok or error.
    ///
    /// `ok: false` means the tool call was REJECTED before execution:
    /// - Unknown tool name
    /// - Missing required arguments
    /// - Extra arguments that don't exist on the tool
    /// - Argument type mismatch
    ///
    /// The `error` field tells the model EXACTLY what was wrong so it
    /// can correct itself on the next turn.
    ToolResult {
        tool: String,
        ok: bool,
        output: String,
        /// Present only when `ok == false`. Human-readable explanation
        /// of why the tool call was rejected.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl MessageVariant {
    /// Role tag used in LLM prompt rendering.
    pub fn role_prefix(&self) -> &'static str {
        match self {
            MessageVariant::System { .. } => "System:",
            MessageVariant::User { .. } => "User:",
            MessageVariant::Model { .. } => "Model:",
            MessageVariant::Tool { .. } => "Tool:",
            MessageVariant::Compaction { .. } => "System:",
            MessageVariant::Facts { .. } => "System:",
            MessageVariant::Thinking { .. } => "Thinking:",
            MessageVariant::ToolCall { .. } => "Tool:",
            MessageVariant::ToolResult { .. } => "Tool:",
        }
    }

    /// Body text for LLM prompt rendering.
    pub fn body(&self) -> String {
        match self {
            MessageVariant::System { text }
            | MessageVariant::User { text }
            | MessageVariant::Model { text }
            | MessageVariant::Tool { text }
            | MessageVariant::Compaction { text }
            | MessageVariant::Thinking { text } => text.clone(),
            MessageVariant::Facts { items } => {
                let lines: Vec<String> = items
                    .iter()
                    .map(|item| format!("- {}", item.content))
                    .collect();
                format!("RELEVANT FACTS:\n{}", lines.join("\n"))
            }
            MessageVariant::ToolCall { tool, arguments } => {
                format!("Action: {} with arguments: {}", tool, arguments)
            }
            MessageVariant::ToolResult {
                tool,
                ok,
                output,
                error,
            } => {
                if *ok {
                    format!("Action {}: {}", tool, output)
                } else {
                    format!(
                        "Action {} error: {}",
                        tool,
                        error.as_deref().unwrap_or("unknown")
                    )
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactItem {
    pub fact_id: String,
    pub content: String,
}

// ── Pinned Data ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedData {
    pub kind: PinnedDataKind,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinnedDataKind {
    Plan,
    FileContent,
    Instruction,
}

// ── Session methods ────────────────────────────────────────────────

impl Session {
    pub fn push(&mut self, variant: MessageVariant) -> u64 {
        let index = self.next_message_index;
        let msg = Message::new(index, variant);
        self.messages.push(msg);
        self.next_message_index += 1;
        index
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn transcript_dir(&self, data_dir: &Path) -> PathBuf {
        data_dir.join("sessions").join(&self.id.0)
    }

    pub fn current_transcript_path(&self, data_dir: &Path) -> PathBuf {
        self.transcript_dir(data_dir)
            .join(format!("transcript-{:03}.jsonl", self.transcript_file_index))
    }

    pub fn index_path(&self, data_dir: &Path) -> PathBuf {
        self.transcript_dir(data_dir).join("index.json")
    }
}

// ── Registry ────────────────────────────────────────────────────────

#[derive(Default)]
pub struct SessionRegistry {
    sessions: HashMap<SessionId, Arc<RwLock<Session>>>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    pub fn insert(&mut self, session: Session) -> Arc<RwLock<Session>> {
        let id = session.id.clone();
        let ptr = Arc::new(RwLock::new(session));
        self.sessions.insert(id, Arc::clone(&ptr));
        ptr
    }

    pub fn get(&self, id: &SessionId) -> Option<Arc<RwLock<Session>>> {
        self.sessions.get(id).cloned()
    }

    pub fn remove(&mut self, id: &SessionId) -> Option<Arc<RwLock<Session>>> {
        self.sessions.remove(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_variant_role_prefix() {
        assert_eq!(
            MessageVariant::System {
                text: "".into()
            }
            .role_prefix(),
            "System:"
        );
        assert_eq!(
            MessageVariant::User {
                text: "".into()
            }
            .role_prefix(),
            "User:"
        );
        assert_eq!(
            MessageVariant::Model {
                text: "".into()
            }
            .role_prefix(),
            "Model:"
        );
        assert_eq!(
            MessageVariant::Tool {
                text: "".into()
            }
            .role_prefix(),
            "Tool:"
        );
        assert_eq!(
            MessageVariant::Thinking {
                text: "".into()
            }
            .role_prefix(),
            "Thinking:"
        );
    }

    #[test]
    fn session_id_serde() {
        let id = SessionId("test_session".into());
        let json = serde_json::to_string(&id).unwrap();
        let back: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
    }

    #[test]
    fn session_kind_serde() {
        for kind in [
            SessionKind::Conversation,
            SessionKind::Main,
            SessionKind::Implementation,
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            let back: SessionKind = serde_json::from_str(&json).unwrap();
            assert_eq!(kind, back);
        }
    }

    #[test]
    fn session_push_increments_index() {
        let mut session = Session {
            id: SessionId("test".into()),
            kind: SessionKind::Implementation,
            state: SessionState::Active,
            system_prompt: String::new(),
            pinned_data: vec![],
            messages: vec![],
            next_message_index: 0,
            transcript_file_index: 0,
        };

        assert_eq!(
            session.push(MessageVariant::System {
                text: "hello".into()
            }),
            0
        );
        assert_eq!(
            session.push(MessageVariant::Model {
                text: "hi".into()
            }),
            1
        );
        assert_eq!(session.len(), 2);
        assert_eq!(session.messages[0].index, 0);
        assert_eq!(session.messages[1].index, 1);
    }

    #[test]
    fn session_registry_roundtrip() {
        let mut reg = SessionRegistry::new();
        let session = Session {
            id: SessionId("s1".into()),
            kind: SessionKind::Main,
            state: SessionState::Passive,
            system_prompt: String::new(),
            pinned_data: vec![],
            messages: vec![],
            next_message_index: 0,
            transcript_file_index: 0,
        };
        let ptr = reg.insert(session);
        assert!(reg.get(&SessionId("s1".into())).is_some());
        assert!(reg.get(&SessionId("s2".into())).is_none());

        let removed = reg.remove(&SessionId("s1".into()));
        assert!(removed.is_some());
        assert!(reg.get(&SessionId("s1".into())).is_none());

        // ptr still valid — Arc strong count > 0
        drop(ptr);
    }

    #[test]
    fn fact_item_serde() {
        let item = FactItem {
            fact_id: "f1".into(),
            content: "project uses Rust".into(),
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: FactItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.fact_id, "f1");
        assert_eq!(back.content, "project uses Rust");
    }
}
