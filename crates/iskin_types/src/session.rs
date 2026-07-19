//! Session model — persistent, resumable reasoning unit.
//!
//! Replaces the flat `Transcript` with a structured message log where every
//! entry carries a monotonic index, explicit variant, and a rich timestamp.

use std::collections::HashMap;
use std::io;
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
/// REPLACEMENT for Transcript — Session owns message index + persistence paths.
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
    pub next_message_index: u64,
    pub transcript_file_index: u64,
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
    System { text: String },

    /// User message text.
    User { text: String },

    /// Model text response (not thinking).
    Model { text: String },

    /// Markdown or plain-text content rendered by a tool (action log, result record).
    Tool { text: String },

    /// Synthetic message injected by the system.
    ///
    /// - First message of transcript-000.jsonl: `"session start"`
    /// - First message of transcript-N.jsonl (N > 0): compaction summary
    ///   of everything above the keep limit.
    ///
    /// No special metadata — the transcript file index IS the compaction marker.
    Compaction { text: String },

    /// One or more facts injected by the memory layer (selector).
    /// Batched into one message so the transcript doesn't blow up with
    /// individual fact-insertion noise.
    Facts { items: Vec<FactItem> },

    /// Model's chain-of-thought / reasoning.
    Thinking { text: String },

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
    /// Create a new session with the given id, kind, and state.
    ///
    /// The system prompt is empty and must be set separately.
    /// `next_message_index` starts at 0; `transcript_file_index` starts at 0.
    pub fn new(id: SessionId, kind: SessionKind, state: SessionState) -> Self {
        Self {
            id,
            kind,
            state,
            system_prompt: String::new(),
            pinned_data: Vec::new(),
            messages: Vec::new(),
            next_message_index: 0,
            transcript_file_index: 0,
        }
    }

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
        self.transcript_dir(data_dir).join(format!(
            "transcript-{:03}.jsonl",
            self.transcript_file_index
        ))
    }

    pub fn index_path(&self, data_dir: &Path) -> PathBuf {
        self.transcript_dir(data_dir).join("index.json")
    }
}

// ── Session index (on-disk metadata) ─────────────────────────────━

/// Serialised form of `index.json` — the on-disk metadata for a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionIndex {
    kind: SessionKind,
    state: SessionState,
    system_prompt: String,
    latest: String,
    #[serde(default)]
    pinned_data: Vec<PinnedData>,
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

    /// Scan `{data_dir}/sessions/` and load every session found on disk into
    /// the registry. Only the latest `transcript-NNN.jsonl` is loaded into
    /// memory — full history stays on disk.
    ///
    /// Returns the number of sessions loaded.
    pub fn load_from_disk(data_dir: &Path) -> io::Result<Self> {
        let sessions_dir = data_dir.join("sessions");
        let mut registry = Self::new();

        let entries = match std::fs::read_dir(&sessions_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // No sessions directory yet — return empty registry.
                return Ok(registry);
            }
            Err(err) => return Err(err),
        };

        for entry in entries {
            let entry = entry?;
            let path = entry.path();

            // Only process directories (each dir is one session).
            // Skip the archive directory.
            if !path.is_dir() {
                continue;
            }
            let dir_name = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name,
                None => continue,
            };
            if dir_name == "archive" {
                continue;
            }

            let session_id = SessionId(dir_name.to_string());

            // Read index.json.
            let index_path = path.join("index.json");
            let index_json = match std::fs::read_to_string(&index_path) {
                Ok(json) => json,
                Err(_) => {
                    // No readable index.json — skip this session.
                    continue;
                }
            };
            let index: SessionIndex = match serde_json::from_str(&index_json) {
                Ok(idx) => idx,
                Err(_) => {
                    // Invalid index.json — skip this session.
                    continue;
                }
            };

            // Determine transcript_file_index from the latest file name.
            let transcript_file_index = parse_transcript_number(&index.latest)
                .unwrap_or(0);

            // Load the latest transcript file.
            let transcript_path = path.join(&index.latest);
            let messages = match load_transcript_file(&transcript_path) {
                Ok(msgs) => msgs,
                Err(_) => {
                    // Could not load transcript — skip this session.
                    continue;
                }
            };

            // next_message_index is one past the highest index seen.
            let next_message_index = messages
                .last()
                .map(|msg| msg.index + 1)
                .unwrap_or(0);

            let session = Session {
                id: session_id,
                kind: index.kind,
                state: index.state,
                system_prompt: index.system_prompt,
                pinned_data: index.pinned_data,
                messages,
                next_message_index,
                transcript_file_index,
            };

            registry.insert(session);
        }

        Ok(registry)
    }

    /// Move a session directory to the archive (`sessions/archive/{id}/`),
    /// then remove it from the registry.
    ///
    /// Returns `Ok(())` if the session was archived; `Ok(())` if it wasn't
    /// in the registry (no-op). Errors indicate filesystem problems.
    pub fn archive(&mut self, session_id: &SessionId, data_dir: &Path) -> io::Result<()> {
        let sessions_dir = data_dir.join("sessions");
        let session_dir = sessions_dir.join(&session_id.0);
        let archive_dir = sessions_dir.join("archive").join(&session_id.0);

        // Remove from in-memory registry first — if the move fails, the
        // session is still on disk and can be re-loaded.
        self.sessions.remove(session_id);

        if session_dir.is_dir() {
            // Ensure the archive parent exists.
            if let Some(parent) = archive_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&session_dir, &archive_dir)?;
        }

        Ok(())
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

    /// Number of sessions currently in the registry.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Return an iterator over all session ids currently in the registry.
    pub fn ids(&self) -> impl Iterator<Item = &SessionId> {
        self.sessions.keys()
    }
}

// ── Persistence helpers ─────────────────────────────────────────────

/// Parse the segment number from a transcript file name like
/// `"transcript-003.jsonl"` → `Some(3)`.
fn parse_transcript_number(filename: &str) -> Option<u64> {
    let core = filename
        .strip_prefix("transcript-")?
        .strip_suffix(".jsonl")?;
    core.parse::<u64>().ok()
}

/// Load messages from a transcript JSONL file.
///
/// Each line is a single `Message` serialised as JSON.
fn load_transcript_file(path: &Path) -> io::Result<Vec<Message>> {
    let content = std::fs::read_to_string(path)?;
    let mut messages: Vec<Message> = Vec::new();
    for (_line_num, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Message>(trimmed) {
            Ok(msg) => messages.push(msg),
            Err(_) => {
                // One corrupt line shouldn't drop the whole file — skip it.
            }
        }
    }
    Ok(messages)
}

/// Write the full session transcript to disk: `index.json` + the latest
/// `transcript-NNN.jsonl`.
///
/// Creates the session directory and parent dirs as needed.
pub fn persist_session_to_disk(session: &Session, data_dir: &Path) -> io::Result<()> {
    let dir = session.transcript_dir(data_dir);
    std::fs::create_dir_all(&dir)?;

    // Write index.json.
    let index = SessionIndex {
        kind: session.kind,
        state: session.state,
        system_prompt: session.system_prompt.clone(),
        latest: format!("transcript-{:03}.jsonl", session.transcript_file_index),
        pinned_data: session.pinned_data.clone(),
    };
    let index_json = serde_json::to_string_pretty(&index)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    std::fs::write(session.index_path(data_dir), &index_json)?;

    // Write transcript-NNN.jsonl — one Message per line.
    let transcript_path = session.current_transcript_path(data_dir);
    let mut lines = String::new();
    for msg in &session.messages {
        let line = serde_json::to_string(msg)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
        lines.push_str(&line);
        lines.push('\n');
    }
    std::fs::write(&transcript_path, &lines)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_transcript_number() {
        assert_eq!(parse_transcript_number("transcript-000.jsonl"), Some(0));
        assert_eq!(parse_transcript_number("transcript-003.jsonl"), Some(3));
        assert_eq!(parse_transcript_number("transcript-042.jsonl"), Some(42));
        assert_eq!(parse_transcript_number("index.json"), None);
        assert_eq!(parse_transcript_number("transcript-abc.jsonl"), None);
    }

    #[test]
    fn message_variant_role_prefix() {
        assert_eq!(
            MessageVariant::System { text: "".into() }.role_prefix(),
            "System:"
        );
        assert_eq!(
            MessageVariant::User { text: "".into() }.role_prefix(),
            "User:"
        );
        assert_eq!(
            MessageVariant::Model { text: "".into() }.role_prefix(),
            "Model:"
        );
        assert_eq!(
            MessageVariant::Tool { text: "".into() }.role_prefix(),
            "Tool:"
        );
        assert_eq!(
            MessageVariant::Thinking { text: "".into() }.role_prefix(),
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
    fn session_new_constructor() {
        let session = Session::new(
            SessionId("s1".into()),
            SessionKind::Conversation,
            SessionState::Active,
        );
        assert_eq!(session.id, SessionId("s1".into()));
        assert_eq!(session.kind, SessionKind::Conversation);
        assert_eq!(session.state, SessionState::Active);
        assert!(session.system_prompt.is_empty());
        assert!(session.pinned_data.is_empty());
        assert!(session.messages.is_empty());
        assert_eq!(session.next_message_index, 0);
        assert_eq!(session.transcript_file_index, 0);
    }

    #[test]
    fn session_push_increments_index() {
        let mut session = Session::new(
            SessionId("test".into()),
            SessionKind::Implementation,
            SessionState::Active,
        );

        assert_eq!(
            session.push(MessageVariant::System {
                text: "hello".into()
            }),
            0
        );
        assert_eq!(session.push(MessageVariant::Model { text: "hi".into() }), 1);
        assert_eq!(session.len(), 2);
        assert_eq!(session.messages[0].index, 0);
        assert_eq!(session.messages[1].index, 1);
    }

    #[test]
    fn session_registry_roundtrip() {
        let mut reg = SessionRegistry::new();
        let session = Session::new(
            SessionId("s1".into()),
            SessionKind::Main,
            SessionState::Passive,
        );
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
    fn registry_len_and_is_empty() {
        let mut reg = SessionRegistry::new();
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);

        reg.insert(Session::new(
            SessionId("a".into()),
            SessionKind::Conversation,
            SessionState::Active,
        ));
        assert!(!reg.is_empty());
        assert_eq!(reg.len(), 1);

        reg.insert(Session::new(
            SessionId("b".into()),
            SessionKind::Implementation,
            SessionState::Passive,
        ));
        assert_eq!(reg.len(), 2);

        let ids: Vec<String> = reg.ids().map(|id| id.0.clone()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"a".to_string()));
        assert!(ids.contains(&"b".to_string()));
    }

    #[test]
    fn persist_and_load_roundtrip() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        let mut session = Session::new(
            SessionId("test-session".into()),
            SessionKind::Conversation,
            SessionState::Active,
        );
        session.system_prompt = "You are helpful.".to_string();
        session.push(MessageVariant::System {
            text: "session start".into(),
        });
        session.push(MessageVariant::User {
            text: "hello".into(),
        });
        session.push(MessageVariant::Model {
            text: "hi there".into(),
        });

        persist_session_to_disk(&session, data_dir).expect("persist");

        // Load from disk.
        let mut registry =
            SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);

        let loaded = registry.get(&SessionId("test-session".into())).expect("get");
        let loaded = loaded.blocking_read();
        assert_eq!(loaded.id, SessionId("test-session".into()));
        assert_eq!(loaded.kind, SessionKind::Conversation);
        assert_eq!(loaded.state, SessionState::Active);
        assert_eq!(loaded.system_prompt, "You are helpful.");
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.next_message_index, 3);
        assert_eq!(loaded.transcript_file_index, 0);

        // Verify message content.
        match &loaded.messages[1].variant {
            MessageVariant::User { text } => assert_eq!(text, "hello"),
            _ => panic!("expected User variant"),
        }
    }

    #[test]
    fn load_from_disk_empty_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry =
            SessionRegistry::load_from_disk(tmp.path()).expect("load");
        assert!(registry.is_empty());
    }

    #[test]
    fn load_from_disk_skips_corrupt_sessions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        // Create a valid session.
        let mut session = Session::new(
            SessionId("good".into()),
            SessionKind::Conversation,
            SessionState::Active,
        );
        session.push(MessageVariant::System {
            text: "start".into(),
        });
        persist_session_to_disk(&session, data_dir).expect("persist good");

        // Create a session dir with a corrupt index.json.
        let bad_dir = data_dir.join("sessions").join("bad");
        std::fs::create_dir_all(&bad_dir).expect("create bad dir");
        std::fs::write(bad_dir.join("index.json"), "not valid json")
            .expect("write corrupt index");

        // Create a session dir with no index.json at all.
        let no_index_dir = data_dir.join("sessions").join("no-index");
        std::fs::create_dir_all(&no_index_dir).expect("create no-index dir");

        let registry =
            SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);
        assert!(registry.get(&SessionId("good".into())).is_some());
        assert!(registry.get(&SessionId("bad".into())).is_none());
        assert!(registry.get(&SessionId("no-index".into())).is_none());
    }

    #[test]
    fn archive_moves_session_to_archive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        // Persist a session.
        let mut session = Session::new(
            SessionId("to-archive".into()),
            SessionKind::Implementation,
            SessionState::Passive,
        );
        session.push(MessageVariant::System {
            text: "done".into(),
        });
        persist_session_to_disk(&session, data_dir).expect("persist");
        assert!(data_dir.join("sessions").join("to-archive").is_dir());

        // Load into registry.
        let mut registry =
            SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);

        // Archive.
        registry
            .archive(&SessionId("to-archive".into()), data_dir)
            .expect("archive");

        // Gone from registry.
        assert!(registry.is_empty());

        // Session dir moved to archive.
        assert!(
            !data_dir.join("sessions").join("to-archive").exists(),
            "original session dir should be moved"
        );
        assert!(
            data_dir
                .join("sessions")
                .join("archive")
                .join("to-archive")
                .is_dir(),
            "session dir should be in archive"
        );
    }

    #[test]
    fn archive_nonexistent_session_is_noop() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut registry = SessionRegistry::new();
        registry
            .archive(&SessionId("ghost".into()), tmp.path())
            .expect("archive should not error");
        assert!(registry.is_empty());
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
