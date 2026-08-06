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

use iskin_types::tool::ToolRegistry;
use iskin_types::traits::{LlmCaller, LlmRequest, ToolCall};
use iskin_types::SessionState;

use crate::transcript::Transcript;

/// Crude token estimator: bytes ÷ 4 ≈ tokens.
/// Used for compaction decisions — exact token count is not required.
const BYTES_PER_TOKEN_ESTIMATE: usize = 4;

// ── ID ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

// ── SessionKind ─────────────────────────────────────────────────────

/// Opaque session type tag — defined by the creating stage.
/// The registry does not know its meaning.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKind(String);

impl SessionKind {
    pub const CONVERSATION: &'static str = "conversation";
    pub const MAIN: &'static str = "main";
    pub const IMPLEMENTATION: &'static str = "implementation";

    pub fn new(kind: impl Into<String>) -> Self {
        Self(kind.into())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SessionKind {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

// ── SessionConfig ───────────────────────────────────────────────────

/// Configuration for a session.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionConfig {
    /// When `true`, session data stays in memory only:
    /// flush and compaction are no-ops.
    pub only_ram: bool,
}

// ── Session ─────────────────────────────────────────────────────────

/// Runtime state for a session — pending messages and worker flag.
///
/// Kept under a single `Mutex<RunState>` per session.
#[derive(Debug, Default)]
pub struct RunState {
    pub pending_messages: Vec<MessageVariant>,
    pub is_running: bool,
}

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
    pub compaction_count: u64,

    // ── Runtime state ──
    pub run_state: tokio::sync::Mutex<RunState>,

    /// Resolved tool list string — set after the first LLM call so
    /// `resolved_system_prompt()` can show the actual tools the LLM sees.
    /// Empty until the first `run_one_step` populates it.
    pub resolved_tools: String,
}

// Manual Clone: creates a fresh RunState for the clone.
impl Clone for Session {
    fn clone(&self) -> Self {
        Self {
            id: self.id.clone(),
            kind: self.kind.clone(),
            state: self.state,
            system_prompt: self.system_prompt.clone(),
            pinned_data: self.pinned_data.clone(),
            messages: self.messages.clone(),
            next_message_index: self.next_message_index,
            transcript_file_index: self.transcript_file_index,
            compaction_count: self.compaction_count,
            resolved_tools: self.resolved_tools.clone(),
            run_state: tokio::sync::Mutex::new(RunState::default()),
        }
    }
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
    Model {
        text: String,
        /// Reasoning/thinking tokens (DeepSeek `reasoning_content`).
        /// Preserved across turns for thinking-mode streams.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        /// Tool calls from the assistant's response (function calling format).
        /// Must be preserved so that follow-up `ToolResult` messages
        /// with matching `tool_call_id` are valid in the API message sequence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<ToolCall>>,
    },

    /// Markdown or plain-text content rendered by a tool (action log, result record).
    Tool { text: String },

    /// Synthetic message injected by the system.
    ///
    /// - First message of transcript-000.json: `"session start"`
    /// - First message of transcript-N.json (N > 0): compaction summary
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
        /// Runtime flag — set by tool logic, NOT serialised into transcript.
        /// Only the LAST tool in a batch is checked.
        #[serde(skip, default)]
        should_stop: bool,
        /// Tool call ID from the LLM's tool_calls response.
        /// Used to link tool results back to the assistant's tool call
        /// in multi-turn function calling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
}

impl MessageVariant {
    /// Convenience: Model variant without reasoning content or tool calls.
    pub fn model(text: impl Into<String>) -> Self {
        MessageVariant::Model {
            text: text.into(),
            reasoning_content: None,
            tool_calls: None,
        }
    }

    /// Convenience: Model variant with reasoning content and optional tool calls.
    pub fn model_with_thinking(
        text: impl Into<String>,
        reasoning_content: Option<String>,
        tool_calls: Option<Vec<ToolCall>>,
    ) -> Self {
        MessageVariant::Model {
            text: text.into(),
            reasoning_content,
            tool_calls,
        }
    }

    /// Convenience: ToolResult with should_stop.
    pub fn tool_result(tool: &str, ok: bool, output: &str, should_stop: bool) -> Self {
        MessageVariant::ToolResult {
            tool: tool.to_string(),
            ok,
            output: output.to_string(),
            error: if ok {
                None
            } else {
                Some("tool execution failed".to_string())
            },
            should_stop,
            tool_call_id: None,
        }
    }

    /// Convenience: ToolResult with tool_call_id and should_stop.
    pub fn tool_result_with_id(
        tool: &str,
        ok: bool,
        output: &str,
        should_stop: bool,
        tool_call_id: Option<String>,
    ) -> Self {
        MessageVariant::ToolResult {
            tool: tool.to_string(),
            ok,
            output: output.to_string(),
            error: if ok {
                None
            } else {
                Some("tool execution failed".to_string())
            },
            should_stop,
            tool_call_id,
        }
    }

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
            | MessageVariant::Model { text, .. }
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
                ..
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
            compaction_count: 0,
            resolved_tools: String::new(),
            run_state: tokio::sync::Mutex::new(RunState {
                pending_messages: Vec::new(),
                is_running: false,
            }),
        }
    }

    /// Build a [`Session`] from a [`Transcript`], inferring the session kind
    /// from the stream id prefix.
    pub fn from_transcript(stream_id: &str, transcript: &Transcript) -> Self {
        let kind = if stream_id == "conversation" {
            SessionKind::new(SessionKind::CONVERSATION)
        } else if stream_id == "main" {
            SessionKind::new(SessionKind::MAIN)
        } else {
            SessionKind::new(SessionKind::IMPLEMENTATION)
        };

        let mut session = Self::new(
            SessionId(stream_id.to_string()),
            kind,
            SessionState::Passive,
        );

        for msg in &transcript.pinned {
            session.pinned_data.push(PinnedData {
                kind: PinnedDataKind::Instruction,
                content: msg.render(),
            });
        }
        for msg in &transcript.entries {
            session.messages.push(msg.clone());
        }
        session.next_message_index = transcript.entries.len() as u64;

        session
    }

    pub fn push(&mut self, variant: MessageVariant) -> u64 {
        let index = self.next_message_index;
        let msg = Message::new(index, variant);
        self.messages.push(msg);
        self.next_message_index += 1;
        index
    }

    /// Push a message variant and persist the session to disk immediately.
    ///
    /// This is the preferred way to mutate the transcript — it guarantees
    /// that `load_from_disk` sees the latest state.
    pub fn push_and_persist(
        &mut self,
        variant: MessageVariant,
        base_path: &Path,
    ) -> io::Result<u64> {
        let index = self.push(variant);
        persist_session_to_disk(self, base_path)?;
        Ok(index)
    }

    /// Enqueue a message variant into the pending messages queue.
    /// Used to deliver inbound user messages to the session's inbox.
    pub fn enqueue_message(&self, variant: MessageVariant) {
        // Use try_lock — in practice the RunState mutex is never
        // contended because it's only locked briefly for push/drain.
        let mut state = self.run_state.try_lock().expect("run_state contended");
        state.pending_messages.push(variant);
    }

    /// Render the system prompt with runtime placeholders resolved.
    ///
    /// - `{TOOLS}` → "(available via function calling)"
    /// - `{storage_dir}` → storage_path()
    /// - `{workspace_dir}` → workspace_path()
    ///
    /// The raw `system_prompt` field keeps the placeholders so
    /// `run_one_step` can still substitute `{TOOLS}` with the actual
    /// tool list for the LLM call.
    pub fn resolved_system_prompt(&self) -> String {
        let storage = iskin_config::try_storage_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "{storage_dir}".to_string());
        let workspace = iskin_config::try_workspace_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "{workspace_dir}".to_string());
        let tools = if self.resolved_tools.is_empty() {
            "(not yet resolved)"
        } else {
            &self.resolved_tools
        };
        self.system_prompt
            .replace("{storage_dir}", &storage)
            .replace("{workspace_dir}", &workspace)
            .replace("{TOOLS}", tools)
    }

    /// Render the session as structured LLM messages (OpenAI-compatible).
    ///
    /// System prompt → System. Pinned data → System. Messages map:
    /// - System/Compaction/Facts/Thinking → System
    /// - User → User
    /// - Model → Assistant (with `reasoning_content` preserved)
    /// - Tool/ToolCall → User (legacy text-based format)
    /// - ToolResult → Tool (function calling format with tool_call_id + name)
    pub fn to_llm_messages(&self) -> Vec<iskin_types::LlmMessage> {
        use iskin_types::traits::{LlmMessage, LlmRole};
        let mut messages: Vec<LlmMessage> = Vec::new();

        // System prompt first.
        if !self.system_prompt.is_empty() {
            messages.push(LlmMessage {
                role: LlmRole::System,
                content: self.system_prompt.clone(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            });
        }

        // Pinned data → System.
        for pinned in &self.pinned_data {
            messages.push(LlmMessage {
                role: LlmRole::System,
                content: pinned.content.clone(),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            });
        }

        for msg in &self.messages {
            match &msg.variant {
                MessageVariant::System { text }
                | MessageVariant::Compaction { text }
                | MessageVariant::Thinking { text } => {
                    messages.push(LlmMessage {
                        role: LlmRole::System,
                        content: text.clone(),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::Facts { items } => {
                    let lines: Vec<String> = items
                        .iter()
                        .map(|item| format!("- {}", item.content))
                        .collect();
                    messages.push(LlmMessage {
                        role: LlmRole::System,
                        content: format!("RELEVANT FACTS:\n{}", lines.join("\n")),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::User { text } => {
                    messages.push(LlmMessage {
                        role: LlmRole::User,
                        content: text.clone(),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::Model {
                    text,
                    reasoning_content,
                    tool_calls,
                } => {
                    messages.push(LlmMessage {
                        role: LlmRole::Assistant,
                        content: text.clone(),
                        reasoning_content: reasoning_content.clone(),
                        tool_calls: tool_calls.clone(),
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::Tool { text: tool_text } => {
                    // Legacy text-based format — send as user message.
                    messages.push(LlmMessage {
                        role: LlmRole::User,
                        content: tool_text.clone(),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::ToolCall { tool, arguments } => {
                    messages.push(LlmMessage {
                        role: LlmRole::User,
                        content: format!("Action: {} with arguments: {}", tool, arguments),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::ToolResult {
                    tool,
                    ok,
                    output,
                    error,
                    tool_call_id,
                    ..
                } => {
                    // Only emit role: "tool" when tool_call_id links back to
                    // a preceding assistant message with tool_calls (real
                    // function calling).  Metadata-only ToolResult entries
                    // (tool_call_id: None, e.g. implicit message_to_user)
                    // are skipped here — they stay in the in-memory transcript
                    // but don't break the API message structure.
                    let Some(ref tcid) = tool_call_id else {
                        continue;
                    };
                    let body = if *ok {
                        format!("Action {}: {}", tool, output)
                    } else {
                        format!(
                            "Action {} error: {}",
                            tool,
                            error.as_deref().unwrap_or("unknown")
                        )
                    };
                    messages.push(LlmMessage {
                        role: LlmRole::Tool,
                        content: body,
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: Some(tcid.clone()),
                        name: Some(tool.clone()),
                    });
                }
            }
        }

        messages
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub fn transcript_dir(&self, base_path: &Path) -> PathBuf {
        session_dir(base_path, &self.id.0)
    }

    pub fn current_transcript_path(&self, base_path: &Path) -> PathBuf {
        self.transcript_dir(base_path)
            .join(format!("transcript-{:03}.json", self.transcript_file_index))
    }

    pub fn index_path(&self, base_path: &Path) -> PathBuf {
        self.transcript_dir(base_path).join("index.json")
    }
}

// ── Compaction ────────────────────────────────────────────────────────

impl Session {
    /// Approximate number of tokens consumed by all messages.
    ///
    /// Uses a crude bytes-based estimate: tokens ≈ bytes / 4.
    /// Exact token count is not required — this is a heuristic for
    /// triggering compaction decisions.
    pub fn messages_token_estimate(&self) -> usize {
        self.messages
            .iter()
            .map(|msg| msg.render().len())
            .sum::<usize>()
            / BYTES_PER_TOKEN_ESTIMATE
    }
}

/// Result of [`compute_compaction_layout`]: which messages get compacted
/// vs kept, plus derived indices for the marker text.
#[derive(Debug, Clone)]
pub struct CompactionLayout {
    /// Number of messages that will be compacted (those above `keep_from_idx`).
    pub compacted_count: usize,
    /// Index into `session.messages` where kept messages start.
    pub keep_from_idx: usize,
    /// The `Message::index` of the first kept message.
    pub first_kept_index: u64,
    /// The `Message::index` of the last compacted message (0 when nothing compacted).
    pub last_compacted_index: u64,
}

/// Compute which messages stay and which get compacted for a given
/// `keep_recent_tokens` budget.
///
/// Walks the message list backwards from the tail, accumulating rendered
/// bytes until the budget is exhausted. Everything before that point is
/// the compacted span.
pub fn compute_compaction_layout(session: &Session, keep_recent_tokens: usize) -> CompactionLayout {
    let keep_byte_budget = keep_recent_tokens.saturating_mul(BYTES_PER_TOKEN_ESTIMATE);

    let mut tail_bytes: usize = 0;
    let mut keep_from_idx: usize = session.messages.len();
    for (i, msg) in session.messages.iter().enumerate().rev() {
        let msg_bytes = msg.render().len();
        if tail_bytes + msg_bytes > keep_byte_budget && i > 0 {
            keep_from_idx = i + 1;
            break;
        }
        tail_bytes += msg_bytes;
        keep_from_idx = i;
    }

    let compacted_count = keep_from_idx;
    let first_kept_index = session
        .messages
        .get(keep_from_idx)
        .map(|msg| msg.index)
        .unwrap_or(0);
    let last_compacted_index = if compacted_count > 0 {
        session
            .messages
            .get(compacted_count - 1)
            .map(|msg| msg.index)
            .unwrap_or(0)
    } else {
        0
    };

    CompactionLayout {
        compacted_count,
        keep_from_idx,
        first_kept_index,
        last_compacted_index,
    }
}

/// Generate the default deterministic compaction summary text.
/// Used when LLM-generated summary is unavailable (registry compaction,
/// tests, or LLM call failure).
pub fn default_compaction_text(layout: &CompactionLayout) -> String {
    if layout.compacted_count == 0 {
        "session start".to_string()
    } else {
        format!(
            "Compacted {} messages (indices 0–{}). Transcript continues at message {}.",
            layout.compacted_count, layout.last_compacted_index, layout.first_kept_index
        )
    }
}

/// Build a new [`Session`] from a compaction layout and summary text.
/// Internal helper — callers use [`compact_session`] or
/// [`compact_session_with_text`].
fn build_compacted_session(
    session: &Session,
    layout: &CompactionLayout,
    compaction_text: String,
) -> Session {
    let mut new_messages: Vec<Message> =
        Vec::with_capacity(1 + session.messages.len() - layout.keep_from_idx);

    // First message of every transcript-N.json (N > 0) is a Compaction marker.
    new_messages.push(Message::new(
        session.next_message_index,
        MessageVariant::Compaction {
            text: compaction_text,
        },
    ));

    // Copy kept messages unchanged.
    for msg in &session.messages[layout.keep_from_idx..] {
        new_messages.push(msg.clone());
    }

    let new_next_index = session.next_message_index + 1;

    Session {
        id: session.id.clone(),
        kind: session.kind.clone(),
        state: session.state,
        system_prompt: session.system_prompt.clone(),
        pinned_data: session.pinned_data.clone(),
        messages: new_messages,
        next_message_index: new_next_index,
        transcript_file_index: session.transcript_file_index + 1,
        compaction_count: session.compaction_count + 1,
        resolved_tools: session.resolved_tools.clone(),
        run_state: tokio::sync::Mutex::new(RunState::default()),
    }
}

/// Compact a session: drop old messages, keep the token-tail within
/// `keep_recent_tokens`, and create a new session with an incremented
/// `transcript_file_index`.
///
/// Uses a deterministic summary text. For LLM-generated summaries, use
/// [`compact_session_with_text`] with text produced by an explicit LLM call.
///
/// Returns a new [`Session`] with:
/// - Messages replaced by `[Compaction(summary), tail...]`
/// - `transcript_file_index` incremented by 1
/// - All other fields (id, kind, state, system_prompt, pinned_data,
///   next_message_index) preserved from the original
///
/// The old transcript file on disk is NOT touched — it becomes
/// immutable history.
pub fn compact_session(session: &Session, keep_recent_tokens: usize) -> Session {
    let layout = compute_compaction_layout(session, keep_recent_tokens);
    let text = default_compaction_text(&layout);
    build_compacted_session(session, &layout, text)
}

/// Like [`compact_session`], but with caller-provided compaction summary
/// text (e.g. LLM-generated).
///
/// The caller is responsible for generating the summary — typically via
/// an explicit LLM call with a summarization prompt over the compacted
/// messages (see [`compute_compaction_layout`] to identify them).
pub fn compact_session_with_text(
    session: &Session,
    keep_recent_tokens: usize,
    compaction_text: String,
) -> Session {
    let layout = compute_compaction_layout(session, keep_recent_tokens);
    build_compacted_session(session, &layout, compaction_text)
}

/// Check whether a session should be compacted based on its estimated
/// token count.
///
/// Returns `true` when the estimated token count exceeds
/// `max_context_tokens` and compaction would reduce the number of
/// messages (i.e., there's something to compact).
pub fn session_needs_compaction(session: &Session, max_context_tokens: usize) -> bool {
    if session.messages.len() <= 1 {
        return false;
    }
    session.messages_token_estimate() > max_context_tokens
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
    #[serde(default)]
    compaction_count: u64,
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

    /// Scan `{base_path}/sessions/` and load every session found on disk into
    /// the registry. Only the latest `transcript-NNN.json` is loaded into
    /// memory — full history stays on disk.
    ///
    /// Returns an empty registry if no sessions directory exists, or a
    /// registry populated with all valid sessions found on disk.
    pub fn load_from_disk(base_path: &Path) -> io::Result<Self> {
        let sessions_dir = base_path.join("sessions");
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
            let transcript_file_index = parse_transcript_number(&index.latest).unwrap_or(0);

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
            let next_message_index = messages.last().map(|msg| msg.index + 1).unwrap_or(0);

            let session = Session {
                id: session_id,
                kind: index.kind,
                state: index.state,
                system_prompt: index.system_prompt,
                pinned_data: index.pinned_data,
                messages,
                next_message_index,
                transcript_file_index,
                compaction_count: index.compaction_count,
                resolved_tools: String::new(),
                run_state: tokio::sync::Mutex::new(RunState::default()),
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
    pub fn archive(&mut self, session_id: &SessionId, base_path: &Path) -> io::Result<()> {
        let sessions_dir = base_path.join("sessions");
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

    /// Return all sessions currently in the registry.
    pub fn list(&self) -> Vec<&Arc<RwLock<Session>>> {
        self.sessions.values().collect()
    }

    /// Atomically compact a session: replaces the inner Session value
    /// while keeping the `Arc<RwLock<Session>>` pointer unchanged.
    ///
    /// All holders of the pointer see the new data on their next `read()`.
    /// Old transcript files on disk are preserved.
    ///
    /// Returns `true` if the session was found and compacted, `false` if
    /// the session is not in the registry.
    pub async fn compact(&self, session_id: &SessionId, keep_recent_tokens: usize) -> bool {
        let Some(ptr) = self.get(session_id) else {
            return false;
        };
        let old_session = ptr.read().await;
        let new_session = compact_session(&old_session, keep_recent_tokens);
        drop(old_session);

        let mut lock = ptr.write().await;
        *lock = new_session;
        true
    }

    /// Atomically replace a session in the registry with a new value.
    ///
    /// Uses `*lock = new_session` — the Arc pointer stays, the inner
    /// Session is replaced. All holders see the new data on their next
    /// `read()`.
    ///
    /// Returns `true` if the session was found and replaced, `false` if
    /// the session is not in the registry.
    pub async fn replace(&self, session_id: &SessionId, session: Session) -> bool {
        let Some(ptr) = self.get(session_id) else {
            return false;
        };
        let mut lock = ptr.write().await;
        *lock = session;
        true
    }

    /// Check if a session needs compaction based on its token estimate,
    /// and compact it if needed.
    ///
    /// Returns `true` if compaction was performed, `false` otherwise.
    pub async fn maybe_compact(
        &self,
        session_id: &SessionId,
        max_context_tokens: usize,
        keep_recent_tokens: usize,
    ) -> bool {
        let Some(ptr) = self.get(session_id) else {
            return false;
        };
        let needs = {
            let session = ptr.read().await;
            session_needs_compaction(&session, max_context_tokens)
        };
        if !needs {
            return false;
        }

        // Re-acquire write lock and swap.
        let mut lock = ptr.write().await;
        let new_session = compact_session(&lock, keep_recent_tokens);
        *lock = new_session;
        true
    }

    /// Synchronous version of [`Self::compact`] for callers without an
    /// async runtime (e.g. `persist_transcript` in the orchestrator).
    ///
    /// Uses `try_read`/`try_write` to avoid panicking when called from
    /// a tokio runtime context. Returns `false` if the lock cannot be
    /// acquired (compaction is best-effort).
    pub fn compact_sync(&self, session_id: &SessionId, keep_recent_tokens: usize) -> bool {
        let Some(ptr) = self.get(session_id) else {
            return false;
        };
        let Ok(old_session) = ptr.try_read() else {
            return false;
        };
        let new_session = compact_session(&old_session, keep_recent_tokens);
        drop(old_session);
        let Ok(mut lock) = ptr.try_write() else {
            return false;
        };
        *lock = new_session;
        true
    }

    /// Synchronous version of [`Self::maybe_compact`].
    pub fn maybe_compact_sync(
        &self,
        session_id: &SessionId,
        max_context_tokens: usize,
        keep_recent_tokens: usize,
    ) -> bool {
        let Some(ptr) = self.get(session_id) else {
            return false;
        };
        let needs = {
            let Ok(session) = ptr.try_read() else {
                return false;
            };
            session_needs_compaction(&session, max_context_tokens)
        };
        if !needs {
            return false;
        }
        let Ok(mut lock) = ptr.try_write() else {
            return false;
        };
        let new_session = compact_session(&lock, keep_recent_tokens);
        *lock = new_session;
        true
    }
}

// ── Persistence helpers ─────────────────────────────────────────────

/// Build the on-disk directory for a session: `{base_path}/sessions/{id}`.
pub fn session_dir(base_path: &Path, session_id: &str) -> PathBuf {
    base_path.join("sessions").join(session_id)
}

/// Parse the segment number from a transcript file name like
/// `"transcript-003.json"` → `Some(3)`.
fn parse_transcript_number(filename: &str) -> Option<u64> {
    let core = filename
        .strip_prefix("transcript-")?
        .strip_suffix(".json")?;
    core.parse::<u64>().ok()
}

/// Load messages from a transcript JSONL file.
///
/// Each line is a single `Message` serialised as JSON.
/// Parse a `transcript-NNN.json` file: `{ "messages": [...] }`.
fn load_transcript_file(path: &Path) -> io::Result<Vec<Message>> {
    let content = std::fs::read_to_string(path)?;
    #[derive(serde::Deserialize)]
    struct TranscriptFile {
        messages: Vec<Message>,
    }
    let file: TranscriptFile = serde_json::from_str(&content).map_err(io::Error::other)?;
    Ok(file.messages)
}

/// Write the full session transcript to disk: `index.json` + the latest
/// `transcript-NNN.json`.
///
/// Format: `{ "messages": [...] }` — a single JSON document.
/// Creates the session directory and parent dirs as needed.
/// Persist a session to `{base_path}/sessions/{id}/`.
/// Writes `index.json` and the latest `transcript-NNN.json`.
pub fn persist_session_to_disk(session: &Session, base_path: &Path) -> io::Result<()> {
    let dir = session.transcript_dir(base_path);
    std::fs::create_dir_all(&dir)?;

    // Write index.json.
    let index = SessionIndex {
        kind: session.kind.clone(),
        state: session.state,
        system_prompt: session.system_prompt.clone(),
        latest: format!("transcript-{:03}.json", session.transcript_file_index),
        pinned_data: session.pinned_data.clone(),
        compaction_count: session.compaction_count,
    };
    let index_json = serde_json::to_string_pretty(&index).map_err(io::Error::other)?;
    std::fs::write(session.index_path(base_path), &index_json)?;

    // Write transcript-NNN.json as { "messages": [...] }.
    let transcript_path = session.current_transcript_path(base_path);
    let content = serde_json::json!({
        "messages": &session.messages,
    });
    let json = serde_json::to_string_pretty(&content).map_err(io::Error::other)?;
    std::fs::write(&transcript_path, &json)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::traits::{IskinError, LlmCaller, LlmRequest, LlmResponse};

    #[test]
    fn test_parse_transcript_number() {
        assert_eq!(parse_transcript_number("transcript-000.json"), Some(0));
        assert_eq!(parse_transcript_number("transcript-003.json"), Some(3));
        assert_eq!(parse_transcript_number("transcript-042.json"), Some(42));
        assert_eq!(parse_transcript_number("index.json"), None);
        assert_eq!(parse_transcript_number("transcript-abc.json"), None);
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
        assert_eq!(MessageVariant::model("").role_prefix(), "Model:");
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
            SessionKind::new(SessionKind::CONVERSATION),
            SessionKind::new(SessionKind::MAIN),
            SessionKind::new(SessionKind::IMPLEMENTATION),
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
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        assert_eq!(session.id, SessionId("s1".into()));
        assert_eq!(session.kind, SessionKind::new(SessionKind::CONVERSATION));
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
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );

        assert_eq!(
            session.push(MessageVariant::System {
                text: "hello".into()
            }),
            0
        );
        assert_eq!(session.push(MessageVariant::model("hi")), 1);
        assert_eq!(session.len(), 2);
        assert_eq!(session.messages[0].index, 0);
        assert_eq!(session.messages[1].index, 1);
    }

    #[test]
    fn session_registry_roundtrip() {
        let mut reg = SessionRegistry::new();
        let session = Session::new(
            SessionId("s1".into()),
            SessionKind::new(SessionKind::MAIN),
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
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        ));
        assert!(!reg.is_empty());
        assert_eq!(reg.len(), 1);

        reg.insert(Session::new(
            SessionId("b".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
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
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        session.system_prompt = "You are helpful.".to_string();
        session.push(MessageVariant::System {
            text: "session start".into(),
        });
        session.push(MessageVariant::User {
            text: "hello".into(),
        });
        session.push(MessageVariant::model("hi there"));

        persist_session_to_disk(&session, data_dir).expect("persist");

        // Load from disk.
        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);

        let loaded = registry
            .get(&SessionId("test-session".into()))
            .expect("get");
        let loaded = loaded.blocking_read();
        assert_eq!(loaded.id, SessionId("test-session".into()));
        assert_eq!(loaded.kind, SessionKind::new(SessionKind::CONVERSATION));
        assert_eq!(loaded.state, SessionState::Active);
        assert_eq!(loaded.system_prompt, "You are helpful.");
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.next_message_index, 3);
        assert_eq!(loaded.transcript_file_index, 0);
        assert_eq!(loaded.compaction_count, 0);

        // Verify message content.
        match &loaded.messages[1].variant {
            MessageVariant::User { text } => assert_eq!(text, "hello"),
            _ => panic!("expected User variant"),
        }
    }

    #[test]
    fn load_from_disk_empty_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let registry = SessionRegistry::load_from_disk(tmp.path()).expect("load");
        assert!(registry.is_empty());
    }

    #[test]
    fn load_from_disk_skips_corrupt_sessions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        // Create a valid session.
        let mut session = Session::new(
            SessionId("good".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        session.push(MessageVariant::System {
            text: "start".into(),
        });
        persist_session_to_disk(&session, data_dir).expect("persist good");

        // Create a session dir with a corrupt index.json.
        let bad_dir = data_dir.join("sessions").join("bad");
        std::fs::create_dir_all(&bad_dir).expect("create bad dir");
        std::fs::write(bad_dir.join("index.json"), "not valid json").expect("write corrupt index");

        // Create a session dir with no index.json at all.
        let no_index_dir = data_dir.join("sessions").join("no-index");
        std::fs::create_dir_all(&no_index_dir).expect("create no-index dir");

        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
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
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Passive,
        );
        session.push(MessageVariant::System {
            text: "done".into(),
        });
        persist_session_to_disk(&session, data_dir).expect("persist");
        assert!(data_dir.join("sessions").join("to-archive").is_dir());

        // Load into registry.
        let mut registry = SessionRegistry::load_from_disk(data_dir).expect("load");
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
    fn compact_session_creates_new_file_index() {
        let mut session = Session::new(
            SessionId("test".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        // Add many messages to exceed any reasonable token budget.
        for i in 0..100 {
            session.push(MessageVariant::model(format!(
                    "This is a very verbose message number {i} with lots of padding text to fill up the transcript and make it exceed the token budget for compaction tests"
                )));
        }
        assert_eq!(session.transcript_file_index, 0);

        let compacted = compact_session(&session, 1000); // tiny keep budget — will compact

        // transcript_file_index incremented.
        assert_eq!(compacted.transcript_file_index, 1);
        // next_message_index incremented (the Compaction marker takes an index).
        assert_eq!(compacted.next_message_index, session.next_message_index + 1);
        // First message should be a Compaction variant.
        assert!(matches!(
            compacted.messages[0].variant,
            MessageVariant::Compaction { .. }
        ));
        // The compaction message should mention how many messages were compacted.
        match &compacted.messages[0].variant {
            MessageVariant::Compaction { text } => {
                assert!(text.contains("Compacted"));
                assert!(text.contains("messages"));
                assert!(text.contains("Transcript continues"));
            }
            _ => unreachable!(),
        }
        // The kept messages should be the tail of the original.
        assert!(compacted.messages.len() < session.messages.len());
        assert!(compacted.messages.len() >= 2); // compaction + at least 1 kept
                                                // Original session unchanged.
        assert_eq!(session.transcript_file_index, 0);
    }

    #[test]
    fn compact_session_idempotent_preserves_fields() {
        let mut session = Session::new(
            SessionId("keep-me".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Passive,
        );
        session.system_prompt = "You are a helpful assistant.".to_string();
        session.pinned_data.push(PinnedData {
            kind: PinnedDataKind::Instruction,
            content: "pinned rule".to_string(),
        });
        for i in 0..50 {
            session.push(MessageVariant::model(format!("Message {i}")));
        }

        let compacted = compact_session(&session, 500);

        // Identity fields preserved.
        assert_eq!(compacted.id, SessionId("keep-me".into()));
        assert_eq!(compacted.kind, SessionKind::new(SessionKind::CONVERSATION));
        assert_eq!(compacted.state, SessionState::Passive);
        assert_eq!(compacted.system_prompt, "You are a helpful assistant.");
        assert_eq!(compacted.pinned_data.len(), 1);
        assert_eq!(compacted.pinned_data[0].kind, PinnedDataKind::Instruction);
        assert_eq!(compacted.pinned_data[0].content, "pinned rule");
    }

    #[test]
    fn compact_session_preserves_message_indices_for_kept_messages() {
        let mut session = Session::new(
            SessionId("idx-test".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        for i in 0..10 {
            session.push(MessageVariant::model(format!("msg {i} with padding to make it longer than one or two chars so the budget triggers compaction")));
        }

        let compacted = compact_session(&session, 200);

        // The compaction message should have a new index (next_message_index from original).
        assert_eq!(compacted.messages[0].index, session.next_message_index);

        // Kept messages should retain their original indices.
        for (i, msg) in compacted.messages.iter().skip(1).enumerate() {
            let original_idx = session.messages.len() - compacted.messages.len() + 1 + i;
            assert_eq!(
                msg.index, session.messages[original_idx].index,
                "message at position {i} in compacted should have original index"
            );
        }
    }

    #[test]
    fn session_needs_compaction_detects_exceeded_budget() {
        let mut session = Session::new(
            SessionId("big".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        // Add many verbose messages.
        for i in 0..200 {
            session.push(MessageVariant::model(format!(
                    "This is message {i} with a lot of extra text that will make the transcript grow beyond the token limit for the compaction test"
                )));
        }

        // Should need compaction with a tiny budget.
        assert!(session_needs_compaction(&session, 10));
        // Should NOT need compaction with a huge budget.
        assert!(!session_needs_compaction(&session, 100_000));
    }

    #[test]
    fn session_needs_compaction_returns_false_for_empty() {
        let session = Session::new(
            SessionId("empty".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        assert!(!session_needs_compaction(&session, 1));
    }

    #[test]
    fn compact_session_with_single_message_does_not_lose_it() {
        let mut session = Session::new(
            SessionId("single".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        session.push(MessageVariant::Compaction {
            text: "session start".into(),
        });

        // keep_recent_tokens high enough not to compact.
        let compacted = compact_session(&session, 100_000);

        // No messages compacted — keep_from_idx stays at 0.
        // But the Compaction marker is still prepended.
        assert_eq!(compacted.messages.len(), 2); // compaction marker + original
        assert!(matches!(
            compacted.messages[0].variant,
            MessageVariant::Compaction { .. }
        ));
        // The kept message.
        assert!(matches!(
            compacted.messages[1].variant,
            MessageVariant::Compaction { .. }
        ));
    }

    #[test]
    fn compact_session_roundtrip_via_persist() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        let mut session = Session::new(
            SessionId("roundtrip".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        session.push(MessageVariant::Compaction {
            text: "session start".into(),
        });
        for i in 0..50 {
            session.push(MessageVariant::model(format!(
                "verbose message {i} with extra padding text to make the overall transcript larger"
            )));
        }
        persist_session_to_disk(&session, data_dir).expect("persist original");
        assert!(data_dir
            .join("sessions/roundtrip/transcript-000.json")
            .exists());

        // Compact.
        let compacted = compact_session(&session, 300);
        persist_session_to_disk(&compacted, data_dir).expect("persist compacted");

        // Original file preserved.
        assert!(data_dir
            .join("sessions/roundtrip/transcript-000.json")
            .exists());
        // New file created.
        assert!(data_dir
            .join("sessions/roundtrip/transcript-001.json")
            .exists());

        // index.json points to the new file.
        let index_json =
            std::fs::read_to_string(data_dir.join("sessions/roundtrip/index.json")).unwrap();
        assert!(index_json.contains("transcript-001.json"));

        // Reload from disk — should load the latest (compacted) version.
        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);
        let loaded = registry.get(&SessionId("roundtrip".into())).expect("get");
        let loaded = loaded.blocking_read();
        assert_eq!(loaded.transcript_file_index, 1);
        assert_eq!(loaded.compaction_count, 1);
        // Should have compaction message.
        assert!(matches!(
            loaded.messages[0].variant,
            MessageVariant::Compaction { .. }
        ));
    }

    #[test]
    fn messages_token_estimate_is_nonzero_for_populated_session() {
        let mut session = Session::new(
            SessionId("count".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        for _ in 0..10 {
            session.push(MessageVariant::model("some text"));
        }
        assert!(session.messages_token_estimate() > 0);
    }

    #[test]
    fn messages_token_estimate_is_zero_for_empty_session() {
        let session = Session::new(
            SessionId("empty".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        assert_eq!(session.messages_token_estimate(), 0);
    }

    /// compact_sync must not panic when called from a tokio async context
    /// (it uses try_read/try_write, not blocking_read/blocking_write).
    #[tokio::test]
    async fn compact_sync_does_not_panic_in_async_context() {
        let mut registry = SessionRegistry::new();
        let mut session = Session::new(
            SessionId("big".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Active,
        );
        // Fill with many messages to ensure it exceeds any token budget.
        for i in 0..200 {
            session.push(MessageVariant::model(format!(
                    "This is a very verbose message number {i} with lots of padding text to fill up the transcript"
                )));
        }
        registry.insert(session);

        // Call compact_sync from within a tokio async task — must not panic.
        let did_compact = registry.compact_sync(&SessionId("big".into()), 100);
        assert!(did_compact, "compact_sync should succeed");

        // Verify the session was compacted.
        let ptr = registry.get(&SessionId("big".into())).unwrap();
        let compacted = ptr.read().await;
        assert!(
            compacted.messages.len() < 200,
            "session should be compacted"
        );
    }

    // ── Thinking blocks integration test ──────────────────────────

    /// Mock LLM caller that returns a fixed response with thinking content.
    struct ThinkingMock {
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<iskin_types::traits::ToolCall>,
    }

    #[async_trait::async_trait]
    impl LlmCaller for ThinkingMock {
        async fn call(&self, _request: LlmRequest) -> Result<LlmResponse, IskinError> {
            Ok(LlmResponse {
                text: self.text.clone(),
                thinking: self.thinking.clone(),
                tool_calls: self.tool_calls.clone(),
            })
        }
    }

    /// Integration test: session + mock LLM with thinking → transcript
    /// must contain Thinking entry before Model entry, and the Model
    /// entry must carry `reasoning_content`.
    #[tokio::test]
    async fn thinking_blocks_appear_in_transcript() {
        // Set up temporary storage/workspace paths (needed for persist).
        let temp_dir = tempfile::TempDir::new().expect("tempdir");
        iskin_config::set_storage_path(temp_dir.path().to_path_buf());
        iskin_config::set_workspace_path(temp_dir.path().to_path_buf());
        // 1. Create a session with a minimal system prompt.
        let mut session = Session::new(
            SessionId("thinking-test".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        session.system_prompt = "You are an AI.".to_string();

        // 2. Push a user message.
        session.push(MessageVariant::User {
            text: "hello".to_string(),
        });

        // 3. Create the session pointer and mock LLM.
        let session_ptr = Arc::new(RwLock::new(session));
        let mock_llm: Arc<dyn LlmCaller + Send + Sync> = Arc::new(ThinkingMock {
            text: "Hello, human!".to_string(),
            thinking: Some("Let me think about how to respond to 'hello'...".to_string()),
            tool_calls: vec![],
        });
        let tools = ToolRegistry::new();

        // 4. Run one step.
        let continued = run_one_step(&session_ptr, "You are an AI.", &mock_llm, &tools, None).await;

        // No tool_calls → should stop (return false).
        assert!(!continued, "session should stop after text-only response");

        // 5. Verify transcript entries.
        let session = session_ptr.read().await;
        let messages = &session.messages;

        // Expected order in messages: User, Thinking, Model
        // (System prompt is stored separately in session.system_prompt,
        //  not in the messages list — it's spliced in by to_llm_messages
        //  and by the WebSocket API.)
        assert_eq!(
            messages.len(),
            3,
            "expected 3 entries (User, Thinking, Model), got {}: {:?}",
            messages.len(),
            messages.iter().map(|m| m.variant.role_prefix()).collect::<Vec<_>>()
        );

        // Entry 0: User
        assert!(
            matches!(messages[0].variant, MessageVariant::User { .. }),
            "entry 0 must be User, got: {}",
            messages[0].variant.role_prefix()
        );

        // Entry 1: Thinking
        let thinking_text = match &messages[1].variant {
            MessageVariant::Thinking { text } => text.clone(),
            other => panic!("entry 1 must be Thinking, got: {}", other.role_prefix()),
        };
        assert!(
            !thinking_text.is_empty(),
            "thinking block must not be empty"
        );
        assert!(
            thinking_text.contains("Let me think"),
            "thinking must contain mock thinking text, got: {thinking_text}"
        );

        // Entry 2: Model with reasoning_content
        match &messages[2].variant {
            MessageVariant::Model {
                text,
                reasoning_content,
                tool_calls,
            } => {
                assert_eq!(text, "Hello, human!", "model text must match mock");
                assert_eq!(
                    reasoning_content.as_deref(),
                    Some("Let me think about how to respond to 'hello'..."),
                    "reasoning_content must carry the thinking tokens"
                );
                assert!(tool_calls.is_none(), "no tool_calls expected");
            }
            other => panic!("entry 3 must be Model, got: {}", other.role_prefix()),
        }

        // 6. Verify to_llm_messages() carries reasoning_content for multi-turn.
        let llm_msgs = session.to_llm_messages();
        // Order: System (prompt), User, System (thinking), Assistant (model)
        assert_eq!(
            llm_msgs.len(),
            4,
            "expected 4 LLM messages (System, User, Thinking→System, Assistant), got {}",
            llm_msgs.len()
        );
        assert_eq!(llm_msgs[0].role, iskin_types::traits::LlmRole::System);
        assert_eq!(llm_msgs[1].role, iskin_types::traits::LlmRole::User);
        // Thinking is rendered as System in LLM context.
        assert_eq!(llm_msgs[2].role, iskin_types::traits::LlmRole::System);
        assert_eq!(llm_msgs[3].role, iskin_types::traits::LlmRole::Assistant);
        assert_eq!(
            llm_msgs[3].reasoning_content.as_deref(),
            Some("Let me think about how to respond to 'hello'..."),
            "Assistant message must carry reasoning_content for multi-turn"
        );
    }

    /// push_and_persist writes to messages + disk immediately.
    /// The message must be visible in session.messages without waiting
    /// for a worker drain, and must survive a reload from disk.
    #[test]
    fn push_and_persist_writes_message_immediately() {
        let temp_dir = tempfile::TempDir::new().expect("tempdir");
        iskin_config::set_storage_path(temp_dir.path().to_path_buf());

        let mut session = Session::new(
            SessionId("immediate-test".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Active,
        );
        session.system_prompt = "You are an AI.".to_string();

        // Push a user message via push_and_persist.
        session
            .push_and_persist(
                MessageVariant::User {
                    text: "Привет".to_string(),
                },
                iskin_config::storage_path(),
            )
            .expect("push_and_persist must succeed");

        // 1. Message must be in session.messages IMMEDIATELY.
        assert_eq!(
            session.messages.len(),
            1,
            "message must appear in messages immediately"
        );
        let body = session.messages[0].variant.body();
        assert_eq!(body, "Привет", "message body must match");

        // 2. Message must survive reload from disk.
        let registry = SessionRegistry::load_from_disk(temp_dir.path())
            .expect("load_from_disk must succeed");
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let messages = rt.block_on(async {
            let ptr = registry
                .get(&SessionId("immediate-test".into()))
                .expect("session must exist on disk");
            let s = ptr.read().await;
            s.messages.clone()
        });
        assert_eq!(
            messages.len(),
            1,
            "reloaded session must have the message"
        );
        assert_eq!(messages[0].variant.body(), "Привет");
    }
}

// ── Step execution ───────────────────────────────────────────────────

/// Expand `{TOOLS}` placeholder in a prompt template by removing it.
/// With function calling, tools are sent through the API `tools` array,
/// so the prompt only needs the placeholder removed.
pub fn expand_tools(template: &str) -> String {
    template.replace("{TOOLS}", "")
}

/// Run one reasoning step: LLM call with function calling → tool execution → continuation decision.
///
/// Returns `true` if the session should continue, `false` if it should stop.
///
/// Rules:
/// - LLM response with tool_calls → execute each tool.
/// - Only the LAST tool decides stop/continue (via should_stop).
/// - LLM response with no tool_calls → treat as implicit message_to_user, stop.
/// - `on_tool` callback fires for each executed tool (for side effects like advance signals).
pub async fn run_one_step(
    session_ptr: &Arc<RwLock<Session>>,
    _system_prompt_template: &str,
    llm: &Arc<dyn LlmCaller + Send + Sync>,
    tools: &ToolRegistry,
    on_tool: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> bool {
    let sid = {
        let s = session_ptr.read().await;
        s.id.0.clone()
    };
    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] run_one_step: start",
        sid
    );

    // 0. Consume pending_messages as signal — messages already in
    //    transcript via push_and_persist in Stage0::tick().
    let had_pending = {
        let session = session_ptr.read().await;
        let mut rs = session.run_state.lock().await;
        let had = !rs.pending_messages.is_empty();
        if had {
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[session {}] pending messages signal consumed",
                sid
            );
        }
        rs.pending_messages.clear();
        had
    };

    // 1. Build tool list from session (set at session creation time).
    let tool_list = {
        let session = session_ptr.read().await;
        session.resolved_tools.clone()
    };

    // 2. Build structured messages from session transcript.
    let messages = {
        let session = session_ptr.read().await;
        let mut msgs = session.to_llm_messages();
        // Replace placeholders in the system prompt.
        if let Some(first) = msgs.first_mut() {
            if first.role == iskin_types::traits::LlmRole::System {
                first.content = first.content.replace("{TOOLS}", &tool_list);
                first.content = first.content.replace(
                    "{storage_dir}",
                    &iskin_config::storage_path().display().to_string(),
                );
                first.content = first.content.replace(
                    "{workspace_dir}",
                    &iskin_config::workspace_path().display().to_string(),
                );
            }
        }
        msgs
    };

    // 3. Build LLM request with tools array.
    let openai_tools = tools.to_openai_tools();
    let msg_count = messages.len();
    let tool_count = openai_tools.len();
    let request = LlmRequest {
        messages,
        tools: if openai_tools.is_empty() {
            None
        } else {
            Some(openai_tools)
        },
        ..LlmRequest::from_prompt(String::new())
    };

    // 4. Call LLM.
    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] calling LLM ({} messages, {} tools)",
        sid,
        msg_count,
        tool_count
    );
    let response = match llm.call(request).await {
        Ok(r) => r,
        Err(e) => {
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "[session {}] LLM error: {e}",
                sid
            );
            {
                let mut s = session_ptr.write().await;
                let msg = format!("LLM error: {e}");
                s.push(MessageVariant::model(msg));
                let _ = persist_session_to_disk(&s, iskin_config::storage_path());
            }
            return false;
        }
    };

    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] LLM response: {} chars, {} tool_calls",
        sid,
        response.text.len(),
        response.tool_calls.len()
    );

    // 5. Process tool_calls or implicit message_to_user.
    if !response.tool_calls.is_empty() {
        // LLM called tools — execute each one.
        let mut last_should_stop = false;

        {
            let mut session = session_ptr.write().await;

            // Push thinking block as a separate entry (visible in transcript).
            if let Some(ref thinking_text) = response.thinking {
                session.push(MessageVariant::Thinking {
                    text: thinking_text.clone(),
                });
            }

            session.push(MessageVariant::model_with_thinking(
                response.text.clone(),
                response.thinking.clone(),
                Some(response.tool_calls.clone()),
            ));

            for tc in &response.tool_calls {
                let tool_name = &tc.function.name;
                iskin_logger::log!(
                    iskin_logger::Level::Debug,
                    "[session {}] tool: {}",
                    sid,
                    tool_name
                );

                // Parse arguments as JSON.
                let args: serde_json::Value = match serde_json::from_str(&tc.function.arguments) {
                    Ok(v) => v,
                    Err(e) => {
                        session.push(MessageVariant::tool_result_with_id(
                            tool_name,
                            false,
                            &format!("Failed to parse arguments: {e}"),
                            false,
                            Some(tc.id.clone()),
                        ));
                        continue;
                    }
                };

                // Validate the tool call.
                let validation = if tool_name == "advance_from_0_to_next_stage" {
                    // Validate: plan.md must exist at {storage}/state/plan/stage_0/plan.md.
                    let plan_path = iskin_config::storage_path()
                        .join("state")
                        .join("plan")
                        .join("stage_0")
                        .join("plan.md");
                    if !plan_path.exists() {
                        Err(iskin_types::tool::ValidationError::new(
                            iskin_types::tool::ValidationStage::ToolExists,
                            format!(
                                "plan.md not found at {} — no plan to advance",
                                plan_path.display()
                            ),
                        ))
                    } else {
                        tools.validate(tool_name, &args)
                    }
                } else {
                    tools.validate(tool_name, &args)
                };
                let (ok, output) = match validation {
                    Ok(()) => {
                        // Execute the real tool handler.
                        let tool = tools
                            .get(tool_name)
                            .expect("tool must exist after validation");
                        let exec_result = tool.handler.execute(args.clone()).await;
                        match exec_result {
                            Ok(out) => {
                                // Determine should_stop from tool semantics.
                                let should_stop = match tool_name.as_str() {
                                    "advance_from_0_to_next_stage" | "implementation_complete" => {
                                        true
                                    }
                                    "message_to_user" => {
                                        // Heuristic: if wait is true → stop; if false → continue.
                                        args.get("wait").and_then(|v| v.as_bool()).unwrap_or(true)
                                    }
                                    _ => false,
                                };
                                // Set last_should_stop — only the last tool matters.
                                last_should_stop = should_stop;

                                // Notify the callback AFTER successful validation.
                                if let Some(cb) = on_tool {
                                    cb(tool_name);
                                }

                                (true, out)
                            }
                            Err(e) => (false, e),
                        }
                    }
                    Err(e) => (false, e.to_string()),
                };

                session.push(MessageVariant::tool_result_with_id(
                    tool_name,
                    ok,
                    &output,
                    false, // should_stop only from last tool
                    Some(tc.id.clone()),
                ));
            }
        }

        // 6. Persist session to disk.
        {
            let session = session_ptr.read().await;
            let _ = persist_session_to_disk(&session, iskin_config::storage_path());
        }

        // 6. Consume pending signal and decide continuation.
        let should_continue = {
            let session = session_ptr.read().await;
            let mut rs = session.run_state.lock().await;
            let new_pending = !rs.pending_messages.is_empty();
            rs.pending_messages.clear();
            drop(rs);
            drop(session);

            // Continue if: pending at start, new messages during LLM, or tool says so.
            let cont = had_pending || new_pending || !last_should_stop;
            if !cont {
                let session = session_ptr.read().await;
                let mut rs = session.run_state.lock().await;
                rs.is_running = false;
            }
            cont
        };

        should_continue
    } else {
        // No explicit tool calls — LLM responded with text only.
        iskin_logger::log!(
            iskin_logger::Level::Debug,
            "[session {}] text response (no tool_calls), stopping",
            sid
        );
        // Push the response and stop — no ToolResult marker needed
        // (ToolResult was a text-detection hack; function calling obsoletes it).
        let mut session = session_ptr.write().await;

        // Push thinking block as a separate entry (visible in transcript).
        if let Some(ref thinking_text) = response.thinking {
            session.push(MessageVariant::Thinking {
                text: thinking_text.clone(),
            });
        }

        session.push(MessageVariant::model_with_thinking(
            response.text.clone(),
            response.thinking.clone(),
            None,
        ));

        let new_pending = {
            let mut rs = session.run_state.lock().await;
            let had = !rs.pending_messages.is_empty();
            rs.pending_messages.clear();
            if !had && !had_pending {
                rs.is_running = false;
            }
            had
        };

        let _ = persist_session_to_disk(&session, iskin_config::storage_path());
        had_pending || new_pending
    }
}

/// Run the session in a loop until it stops.
///
/// Calls `run_one_step` repeatedly. After each stop, checks for
/// newly arrived messages — continues if found.
#[allow(clippy::type_complexity)]
pub async fn spawn_session_worker(
    session_ptr: Arc<RwLock<Session>>,
    system_prompt: String,
    llm: Arc<dyn LlmCaller + Send + Sync>,
    tools: Arc<ToolRegistry>,
    on_tool: Option<Arc<dyn Fn(&str) + Send + Sync>>,
) {
    let sid = session_ptr.read().await.id.0.clone();
    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] worker started",
        sid
    );

    // Runtime guard: verify the system prompt contains {TOOLS} before the loop.
    // Without {TOOLS}, tools are invisible to the LLM and function calling won't work.
    if !system_prompt.contains("{TOOLS}") {
        iskin_logger::log!(
            iskin_logger::Level::Error,
            "[session {}] system prompt missing {{TOOLS}} placeholder; tools won't be visible to LLM",
            sid
        );
        return;
    }

    loop {
        let sid = session_ptr.read().await.id.0.clone();
        iskin_logger::log!(
            iskin_logger::Level::Debug,
            "[session {}] worker loop: tick",
            sid
        );
        drop(sid);

        let on_tool_ref: Option<&(dyn Fn(&str) + Send + Sync)> = on_tool.as_deref();

        let cont = run_one_step(&session_ptr, &system_prompt, &llm, &tools, on_tool_ref).await;

        if !cont {
            let session = session_ptr.read().await;
            let mut rs = session.run_state.lock().await;
            if rs.pending_messages.is_empty() {
                rs.is_running = false;
                iskin_logger::log!(
                    iskin_logger::Level::Debug,
                    "[session {}] worker end: stopped (no pending messages)",
                    session.id.0
                );
                break;
            }
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[session {}] worker: new messages arrived, resuming",
                session.id.0
            );
        }
    }
}
