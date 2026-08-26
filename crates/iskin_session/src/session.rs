//! Session model -- persistent, resumable reasoning unit.
//!
//! Replaces the flat `Transcript` with a structured message log where every
//! entry carries a monotonic index, explicit variant, and a rich timestamp.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::RwLock;

use iskin_logger::ExpectLog;
use iskin_types::tool::ToolRegistry;
use iskin_types::traits::{LlmCaller, LlmRequest, ToolCall};
use iskin_types::SessionState;

use crate::transcript::Transcript;

/// Crude token estimator: bytes ÷ 4 ≈ tokens.
/// Used for compaction decisions -- exact token count is not required.
const BYTES_PER_TOKEN_ESTIMATE: usize = 4;

/// Max consecutive text-only replies tolerated in an Internal session
/// before the runner gives up (prevents an infinite retry loop).
const MAX_TEXT_ONLY_RETRIES: u32 = 100;

// ── Self-contained runtime callback types ─────────────────────────────

/// Completion callback -- fires when the session's terminal tool runs.
pub type OnComplete = Arc<dyn Fn() + Send + Sync>;
/// Per-tool callback -- fires for every executed tool.
pub type OnTool = Arc<dyn Fn(&str) + Send + Sync>;

// ── ID ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

// ── SessionKind ─────────────────────────────────────────────────────

/// Opaque session type tag -- defined by the creating stage.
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
    #[must_use]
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

// ── SessionMode ────────────────────────────────────────────────────

/// Whether a session dialogues with the user or does internal work.
///
/// Determines whether a text-only LLM reply is a valid exit:
/// - `Dialogue`: text-only = "done, waiting for the user".
/// - `Internal`: text-only = anomaly (the LLM forgot its terminal tool);
///   completion is signalled ONLY by a terminal tool (`should_stop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SessionMode {
    /// Dialogues with the user.
    Dialogue,
    /// Internal work -- no user dialogue.
    #[default]
    Internal,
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

/// Runtime state for a session -- pending messages and running flag.
///
/// Kept under a single `Mutex<RunState>` per session. Both the pending inbox
/// and the Running/Idle flag live here so they can be read/written from any
/// thread synchronously (no async `tokio::RwLock` required).
#[derive(Debug, Default)]
pub struct RunState {
    pub pending_messages: Vec<MessageVariant>,
    pub state: SessionState,
    /// Consecutive text-only replies in an Internal session (anomaly).
    /// Reset on every tool call; capped at [`MAX_TEXT_ONLY_RETRIES`].
    pub text_only_violations: u32,
}

/// A session is the data you send to the LLM, plus its on-disk transcript.
///
/// REPLACEMENT for Transcript -- Session owns message index + persistence paths.
///
/// LLM API call layout:
///   system_prompt → pinned_data → messages
///
/// ## Concurrency
///
/// A `Session` is always shared behind `Arc<tokio::sync::RwLock<Session>>`
/// (see `SessionRegistry`). The lock is held only briefly:
///   - ~10-20ms during `persist_session_to_disk` (serde serialization + fs
///     write), so readers are blocked for that time on each persist;
///   - microseconds everywhere else (snapshot/clone, push a message).
///
/// The LLM call itself runs WITHOUT the session lock held.
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
    /// Dialogue vs internal work. Determines text-only reply handling.
    pub mode: SessionMode,

    // ── LLM payload ──
    pub system_prompt: String,
    pub pinned_data: Vec<PinnedData>,
    pub messages: Vec<Message>,

    // ── Persistence ──
    pub next_message_index: u64,
    pub transcript_file_index: u64,
    pub compaction_count: u64,

    // ── Runtime state (synchronous, any thread) ──
    // Private: access only through helper methods (state, is_running,
    // set_state, send_message, has_pending, drain_pending, pending_messages).
    //
    // Held for microseconds only (push/pop a Vec, flip the state flag) --
    // never across an await point and never during disk persist (that's the
    // Session RwLock, not this mutex).
    run_state: std::sync::Mutex<RunState>,

    /// Self-reference (set by `SessionRegistry::insert`) so `send_message`
    /// can upgrade to the owning `Arc` and spawn the one-shot runner.
    self_weak: Option<Weak<RwLock<Session>>>,
    /// Tokio runtime handle (captured in `with_runtime`) used to spawn the
    /// runner from the synchronous `send_message`.
    handle: Option<Handle>,

    // ── Self-contained runtime dependencies ──
    // Set at construction via `with_runtime`. `None` for data-only sessions
    // (loaded from disk or built in tests).
    llm: Option<Arc<dyn LlmCaller + Send + Sync>>,
    tools: Option<Arc<ToolRegistry>>,
    /// Fires once when the session's terminal tool executes (`should_stop`).
    on_complete: Option<OnComplete>,
    /// Fires for every executed tool (per-tool side effects).
    on_tool: Option<OnTool>,

    /// Resolved tool list string -- set after the first LLM call so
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
            mode: self.mode,
            system_prompt: self.system_prompt.clone(),
            pinned_data: self.pinned_data.clone(),
            messages: self.messages.clone(),
            next_message_index: self.next_message_index,
            transcript_file_index: self.transcript_file_index,
            compaction_count: self.compaction_count,
            resolved_tools: self.resolved_tools.clone(),
            run_state: std::sync::Mutex::new(RunState::default()),
            self_weak: None,
            handle: None,
            llm: None,
            tools: None,
            on_complete: None,
            on_tool: None,
        }
    }
}

// ── Message ─────────────────────────────────────────────────────────

/// One entry in a session log -- replaces the old `TranscriptEntry`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// Monotonic, unique per-session index (from `next_message_index`).
    pub index: u64,
    pub ts: DateTime<Utc>,
    pub variant: MessageVariant,
}

impl Message {
    #[must_use]
    pub fn new(index: u64, variant: MessageVariant) -> Self {
        Self {
            index,
            ts: Utc::now(),
            variant,
        }
    }

    /// Render the message for the LLM prompt -- role prefix + content.
    #[must_use]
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

    /// Model chain-of-thought / reasoning (DeepSeek `reasoning_content`).
    /// Always a separate block in the transcript, before the model's
    /// response (ModelToolCalls or ModelMessage).
    ModelThinking { text: String },

    /// Model responded with one or more tool calls.
    ModelToolCalls {
        text: String,
        tool_calls: Vec<ToolCall>,
    },

    /// Model responded with plain text -- no tools called.
    /// In conversation sessions this is the reply to the user.
    /// In worker sessions it may be an internal note for the model itself.
    ModelMessage { text: String },

    /// Markdown or plain-text content rendered by a tool (action log, result record).
    Tool { text: String },

    /// Synthetic message injected by the system.
    ///
    /// - First message of transcript-000.json: `"session start"`
    /// - First message of transcript-N.json (N > 0): compaction summary
    ///   of everything above the keep limit.
    ///
    /// No special metadata -- the transcript file index IS the compaction marker.
    Compaction { text: String },

    /// Result of a tool execution -- ok or error.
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
        /// Runtime flag -- set by tool logic, NOT serialised into transcript.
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
    /// Model responded with plain text -- no tools called.
    pub fn model_message(text: impl Into<String>) -> Self {
        MessageVariant::ModelMessage { text: text.into() }
    }

    /// Model responded with one or more tool calls.
    pub fn model_tool_calls(text: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        MessageVariant::ModelToolCalls {
            text: text.into(),
            tool_calls,
        }
    }

    /// Model thinking / chain-of-thought (DeepSeek reasoning_content).
    pub fn model_thinking(text: impl Into<String>) -> Self {
        MessageVariant::ModelThinking { text: text.into() }
    }

    /// Convenience: ToolResult with should_stop.
    #[must_use]
    pub fn tool_result(tool: &str, ok: bool, output: &str, should_stop: bool) -> Self {
        MessageVariant::ToolResult {
            tool: tool.to_string(),
            ok,
            output: output.to_string(),
            error: if ok { None } else { Some(output.to_string()) },
            should_stop,
            tool_call_id: None,
        }
    }

    /// Convenience: ToolResult with tool_call_id and should_stop.
    #[must_use]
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
            error: if ok { None } else { Some(output.to_string()) },
            should_stop,
            tool_call_id,
        }
    }

    /// Role tag used in LLM prompt rendering.
    #[must_use]
    pub fn role_prefix(&self) -> &'static str {
        match self {
            MessageVariant::System { .. } => "System:",
            MessageVariant::User { .. } => "User:",
            MessageVariant::ModelThinking { .. } => "Thinking:",
            MessageVariant::ModelToolCalls { .. } => "Model:",
            MessageVariant::ModelMessage { .. } => "Model:",
            MessageVariant::Tool { .. } => "Tool:",
            MessageVariant::Compaction { .. } => "System:",
            MessageVariant::ToolResult { .. } => "Tool:",
        }
    }

    /// Body text for LLM prompt rendering.
    #[must_use]
    pub fn body(&self) -> String {
        match self {
            MessageVariant::System { text }
            | MessageVariant::User { text }
            | MessageVariant::ModelThinking { text }
            | MessageVariant::ModelMessage { text }
            | MessageVariant::Tool { text }
            | MessageVariant::Compaction { text } => text.clone(),
            MessageVariant::ModelToolCalls { text, tool_calls } => {
                if text.is_empty() {
                    let calls: Vec<String> = tool_calls
                        .iter()
                        .map(|tc| tc.function.name.clone())
                        .collect();
                    format!("Action: {}", calls.join(", "))
                } else {
                    text.clone()
                }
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
    /// Create a new session with the given id, kind, state, and mode.
    ///
    /// The system prompt is empty and must be set separately.
    /// `next_message_index` starts at 0; `transcript_file_index` starts at 0.
    #[must_use]
    pub fn new(id: SessionId, kind: SessionKind, state: SessionState, mode: SessionMode) -> Self {
        Self {
            id,
            kind,
            mode,
            system_prompt: String::new(),
            pinned_data: Vec::new(),
            messages: Vec::new(),
            next_message_index: 0,
            transcript_file_index: 0,
            compaction_count: 0,
            resolved_tools: String::new(),
            run_state: std::sync::Mutex::new(RunState {
                pending_messages: Vec::new(),
                state,
                text_only_violations: 0,
            }),
            self_weak: None,
            handle: None,
            llm: None,
            tools: None,
            on_complete: None,
            on_tool: None,
        }
    }

    /// Attach the self-contained runtime dependencies (LLM caller, tools,
    /// completion and per-tool callbacks). Returns `self` for chaining.
    #[must_use]
    pub fn with_runtime(
        mut self,
        llm: Arc<dyn LlmCaller + Send + Sync>,
        tools: Arc<ToolRegistry>,
        on_complete: OnComplete,
        on_tool: Option<OnTool>,
    ) -> Self {
        self.llm = Some(llm);
        self.tools = Some(tools);
        self.on_complete = Some(on_complete);
        self.on_tool = on_tool;
        self.handle = tokio::runtime::Handle::try_current().ok();
        self
    }

    /// Build a [`Session`] from a [`Transcript`], inferring the session kind
    /// from the stream id prefix.
    #[must_use]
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
            SessionState::Idle,
            SessionMode::default(),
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

    fn push(&mut self, variant: MessageVariant) -> u64 {
        let index = self.next_message_index;
        let msg = Message::new(index, variant);
        self.messages.push(msg);
        self.next_message_index += 1;
        index
    }

    /// Push a message variant and persist the session to disk immediately.
    ///
    /// Every message added to the transcript is written to disk on the spot.
    /// No deferred saves -- what you push is durable before the call returns.
    pub fn push_and_persist(&mut self, variant: MessageVariant) -> io::Result<u64> {
        let index = self.push(variant);
        persist_session_to_disk(self, iskin_config::storage_path())?;
        Ok(index)
    }

    /// Deliver a message to the session's inbox and, if the session is idle,
    /// atomically transition it to Running and spawn the one-shot runner.
    ///
    /// The push + state check + spawn all happen under the same `run_state`
    /// lock, so concurrent senders can never spawn two runners. If a runner
    /// is already active (Running), it will see the new message.
    ///
    /// Synchronous -- safe to call from any thread.
    pub fn send_message(&self, variant: MessageVariant) {
        // Snapshot self-spawn plumbing before locking run_state.
        let weak_arc = self.self_weak.as_ref().and_then(Weak::upgrade);
        let runtime_handle = self.handle.clone();

        let mut g = self.run_state.lock().expect_log("run_state mutex poisoned");
        g.pending_messages.push(variant);

        if g.state == SessionState::Running {
            // Runner alive -- it will see the message.
            return;
        }

        g.state = SessionState::Running;

        match (weak_arc, runtime_handle) {
            (Some(arc), Some(handle)) => {
                drop(g);
                handle.spawn(async move {
                    run_runner(arc).await;
                });
            }
            _ => {
                // No self-ref or no runtime handle (data-only session) --
                // roll back to Idle; the message stays pending.
                g.state = SessionState::Idle;
            }
        }
    }

    /// Check if the pending-messages queue is non-empty.
    pub fn has_pending(&self) -> bool {
        !self
            .run_state
            .lock()
            .expect_log("run_state mutex poisoned")
            .pending_messages
            .is_empty()
    }

    /// Drain the pending-messages queue, returning the drained messages.
    pub fn drain_pending(&self) -> Vec<MessageVariant> {
        let mut guard = self.run_state.lock().expect_log("run_state mutex poisoned");
        std::mem::take(&mut guard.pending_messages)
    }

    /// Current Running/Idle state (synchronous, any thread).
    pub fn state(&self) -> SessionState {
        self.run_state
            .lock()
            .expect_log("run_state mutex poisoned")
            .state
    }

    /// Whether the worker loop is currently processing (Running).
    pub fn is_running(&self) -> bool {
        self.state() == SessionState::Running
    }

    /// Set the Running/Idle state (synchronous, any thread).
    pub fn set_state(&self, state: SessionState) {
        self.run_state
            .lock()
            .expect_log("run_state mutex poisoned")
            .state = state;
    }

    /// Reset the text-only-violation counter (called when the LLM makes a
    /// tool call, breaking a streak of text-only anomalies).
    fn reset_text_only_violations(&self) {
        self.run_state
            .lock()
            .expect_log("run_state mutex poisoned")
            .text_only_violations = 0;
    }

    /// Increment and return the text-only-violation counter (Internal-only
    /// anomaly tracking).
    fn bump_text_only_violations(&self) -> u32 {
        let mut guard = self.run_state.lock().expect_log("run_state mutex poisoned");
        guard.text_only_violations += 1;
        guard.text_only_violations
    }

    /// Snapshot of the pending-messages queue (for tests and diagnostics).
    pub fn pending_messages(&self) -> Vec<MessageVariant> {
        self.run_state
            .lock()
            .expect_log("run_state mutex poisoned")
            .pending_messages
            .clone()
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
    /// - System/Compaction/Facts → System
    /// - User → User
    /// - ModelThinking → skipped (propagated as reasoning_content to next Assistant)
    /// - ModelToolCalls → Assistant with tool_calls
    /// - ModelMessage → Assistant with text
    /// - Tool → User (legacy text-based format)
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

        // Track the last ModelThinking text to propagate as reasoning_content
        // into the next Assistant message (DeepSeek multi-turn requirement).
        let mut pending_thinking: Option<String> = None;

        for msg in &self.messages {
            match &msg.variant {
                MessageVariant::System { text } | MessageVariant::Compaction { text } => {
                    messages.push(LlmMessage {
                        role: LlmRole::System,
                        content: text.clone(),
                        reasoning_content: None,
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::ModelThinking { text } => {
                    // Don't emit -- just hold for the next Assistant message.
                    pending_thinking = Some(text.clone());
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
                MessageVariant::ModelToolCalls { text, tool_calls } => {
                    messages.push(LlmMessage {
                        role: LlmRole::Assistant,
                        content: text.clone(),
                        reasoning_content: pending_thinking.take(),
                        tool_calls: Some(tool_calls.clone()),
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::ModelMessage { text } => {
                    messages.push(LlmMessage {
                        role: LlmRole::Assistant,
                        content: text.clone(),
                        reasoning_content: pending_thinking.take(),
                        tool_calls: None,
                        tool_call_id: None,
                        name: None,
                    });
                }
                MessageVariant::Tool { text: tool_text } => {
                    messages.push(LlmMessage {
                        role: LlmRole::User,
                        content: tool_text.clone(),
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
    /// Exact token count is not required -- this is a heuristic for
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
#[must_use]
pub fn default_compaction_text(layout: &CompactionLayout) -> String {
    if layout.compacted_count == 0 {
        "session start".to_string()
    } else {
        format!(
            "Compacted {} messages (indices 0-{}). Transcript continues at message {}.",
            layout.compacted_count, layout.last_compacted_index, layout.first_kept_index
        )
    }
}

/// Build a new [`Session`] from a compaction layout and summary text.
/// Internal helper -- callers use [`compact_session`] or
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
        mode: session.mode,
        system_prompt: session.system_prompt.clone(),
        pinned_data: session.pinned_data.clone(),
        messages: new_messages,
        next_message_index: new_next_index,
        transcript_file_index: session.transcript_file_index + 1,
        compaction_count: session.compaction_count + 1,
        resolved_tools: session.resolved_tools.clone(),
        run_state: std::sync::Mutex::new(RunState::default()),
        self_weak: None,
        handle: None,
        llm: None,
        tools: None,
        on_complete: None,
        on_tool: None,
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
/// The old transcript file on disk is NOT touched -- it becomes
/// immutable history.
pub fn compact_session(session: &Session, keep_recent_tokens: usize) -> Session {
    let layout = compute_compaction_layout(session, keep_recent_tokens);
    let text = default_compaction_text(&layout);
    build_compacted_session(session, &layout, text)
}

/// Like [`compact_session`], but with caller-provided compaction summary
/// text (e.g. LLM-generated).
///
/// The caller is responsible for generating the summary -- typically via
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

/// Serialised form of `index.json` -- the on-disk metadata for a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionIndex {
    kind: SessionKind,
    #[serde(default)]
    mode: SessionMode,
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
    sessions: std::sync::Mutex<HashMap<SessionId, Arc<RwLock<Session>>>>,
}

impl SessionRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Scan `{base_path}/sessions/` and load every session found on disk into
    /// the registry. Only the latest `transcript-NNN.json` is loaded into
    /// memory -- full history stays on disk.
    ///
    /// Returns an empty registry if no sessions directory exists, or a
    /// registry populated with all valid sessions found on disk.
    pub fn load_from_disk(base_path: &Path) -> io::Result<Self> {
        let sessions_dir = base_path.join("sessions");
        let registry = Self::new();

        let entries = match std::fs::read_dir(&sessions_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                // No sessions directory yet -- return empty registry.
                return Ok(registry);
            }
            Err(err) => return Err(err),
        };

        for entry in entries {
            let dir_entry = entry?;
            let path = dir_entry.path();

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
                    // No readable index.json -- skip this session.
                    continue;
                }
            };
            let index: SessionIndex = match serde_json::from_str(&index_json) {
                Ok(idx) => idx,
                Err(_) => {
                    // Invalid index.json -- skip this session.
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
                    // Could not load transcript -- skip this session.
                    continue;
                }
            };

            // next_message_index is one past the highest index seen.
            let next_message_index = messages.last().map(|msg| msg.index + 1).unwrap_or(0);

            let session = Session {
                id: session_id,
                kind: index.kind,
                mode: index.mode,
                system_prompt: index.system_prompt,
                pinned_data: index.pinned_data,
                messages,
                next_message_index,
                transcript_file_index,
                compaction_count: index.compaction_count,
                resolved_tools: String::new(),
                run_state: std::sync::Mutex::new(RunState {
                    pending_messages: Vec::new(),
                    state: index.state,
                    text_only_violations: 0,
                }),
                self_weak: None,
                handle: None,
                llm: None,
                tools: None,
                on_complete: None,
                on_tool: None,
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
    pub fn archive(&self, session_id: &SessionId, base_path: &Path) -> io::Result<()> {
        let sessions_dir = base_path.join("sessions");
        let session_dir = sessions_dir.join(&session_id.0);
        let archive_dir = sessions_dir.join("archive").join(&session_id.0);

        // Remove from in-memory registry first -- if the move fails, the
        // session is still on disk and can be re-loaded.
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .remove(session_id);

        if session_dir.is_dir() {
            // Ensure the archive parent exists.
            if let Some(parent) = archive_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&session_dir, &archive_dir)?;
        }

        Ok(())
    }

    pub fn insert(&self, session: Session) -> Arc<RwLock<Session>> {
        let id = session.id.clone();
        let ptr = Arc::new(RwLock::new(session));

        // Wire the self-reference so `send_message` can upgrade to the
        // owning Arc and spawn the one-shot runner.
        if let Ok(mut guard) = ptr.try_write() {
            guard.self_weak = Some(Arc::downgrade(&ptr));
        }

        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .insert(id, Arc::clone(&ptr));

        // A session created Running (generation) starts immediately.
        maybe_start_runner(&ptr);

        ptr
    }

    pub fn get(&self, id: &SessionId) -> Option<Arc<RwLock<Session>>> {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .get(id)
            .cloned()
    }

    pub fn remove(&self, id: &SessionId) -> Option<Arc<RwLock<Session>>> {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .remove(id)
    }

    /// Number of sessions currently in the registry.
    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .is_empty()
    }

    /// Return all session ids currently in the registry.
    pub fn ids(&self) -> Vec<SessionId> {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// Return all sessions currently in the registry.
    pub fn list(&self) -> Vec<Arc<RwLock<Session>>> {
        self.sessions
            .lock()
            .expect_log("session registry mutex poisoned")
            .values()
            .cloned()
            .collect()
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
    /// Uses `*lock = new_session` -- the Arc pointer stays, the inner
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
#[must_use]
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
/// Format: `{ "messages": [...] }` -- a single JSON document.
/// Creates the session directory and parent dirs as needed.
/// Persist a session to `{base_path}/sessions/{id}/`.
/// Writes `index.json` and the latest `transcript-NNN.json`.
pub fn persist_session_to_disk(session: &Session, base_path: &Path) -> io::Result<()> {
    let dir = session.transcript_dir(base_path);
    std::fs::create_dir_all(&dir)?;

    // Write index.json.
    let index = SessionIndex {
        kind: session.kind.clone(),
        mode: session.mode,
        state: session.state(),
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

/// Expand `{TOOLS}` placeholder in a prompt template by removing it.
/// With function calling, tools are sent through the API `tools` array,
/// so the prompt only needs the placeholder removed.
#[must_use]
pub fn expand_tools(template: &str) -> String {
    template.replace("{TOOLS}", "")
}

/// Outcome of one `run_one_step` round: whether the runner should continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// More work: a non-terminal tool result must be fed back, or new
    /// pending messages arrived.
    Continue,
    /// The session's work is done for now: a terminal tool fired, or a
    /// (dialogue) text-only reply.
    Complete,
}

/// Run one reasoning step: LLM call with function calling → tool execution →
/// continuation decision.
///
/// Rules:
/// - LLM response with tool_calls → execute each tool (sequentially, outside
///   the session lock).
/// - Only the LAST tool decides stop/continue (via `should_stop`).
/// - LLM response with no tool_calls → `Dialogue`: `Complete`; `Internal`:
///   anomaly feedback + `Continue` (capped).
/// - `on_tool` fires for each executed tool; `on_complete` fires once when the
///   terminal tool (`should_stop`) executes.
pub async fn run_one_step(session_ptr: &Arc<RwLock<Session>>) -> StepOutcome {
    // Self-contained runtime dependencies live on the session.
    let (llm, tools, on_complete, on_tool, sid) = {
        let s = session_ptr.read().await;
        (
            s.llm
                .clone()
                .expect_log("session has no LLM caller (with_runtime not called)"),
            s.tools
                .clone()
                .expect_log("session has no tool registry (with_runtime not called)"),
            s.on_complete.clone(),
            s.on_tool.clone(),
            s.id.0.clone(),
        )
    };
    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] run_one_step: start",
        sid
    );

    // 0. Commit pending messages into the transcript (the inbox is the
    //    signal; the worker moves it into the durable transcript).
    {
        let mut session = session_ptr.write().await;
        let pending = session.drain_pending();
        for variant in pending {
            if let Err(persist_err) = session.push_and_persist(variant) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }
        }
    }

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
                if let Err(persist_err) = s.push_and_persist(MessageVariant::model_message(msg)) {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
                if let Err(persist_err) = persist_session_to_disk(&s, iskin_config::storage_path())
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
            }
            return StepOutcome::Complete;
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
        // Snapshot tool calls + push the model response under a short lock.
        let tool_calls = {
            let mut session = session_ptr.write().await;

            // Push thinking as a separate block (before model response).
            if let Some(ref thinking_text) = response.thinking {
                if let Err(persist_err) =
                    session.push_and_persist(MessageVariant::model_thinking(thinking_text.clone()))
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
            }

            // Model response with tool calls -- no reasoning_content (already in ModelThinking).
            if let Err(persist_err) = session.push_and_persist(MessageVariant::model_tool_calls(
                response.text.clone(),
                response.tool_calls.clone(),
            )) {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }

            response.tool_calls.clone()
        };

        // Execute tools OUTSIDE the session write-lock: the lock is never held
        // across the `.await` on tool execution (so `send_message`/`is_running`
        // from other threads are not blocked while a tool runs). Tools still run
        // sequentially -- no parallel tool execution.
        let mut last_should_stop = false;
        let mut results: Vec<(String, bool, String, String)> = Vec::with_capacity(tool_calls.len());

        for tc in &tool_calls {
            let tool_name = tc.function.name.clone();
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
                    results.push((
                        tool_name.clone(),
                        false,
                        format!("Failed to parse arguments: {e}"),
                        tc.id.clone(),
                    ));
                    continue;
                }
            };

            // Validate the tool call.
            let validation = tools.validate(&tool_name, &args);
            let (ok, output) = match validation {
                Ok(()) => {
                    // Execute the real tool handler.
                    let tool = tools
                        .get(&tool_name)
                        .expect_log("tool must exist after validation");
                    let exec_result = tool.handler.execute(args.clone()).await;
                    match exec_result {
                        Ok(out) => {
                            // Terminal status comes from the tool's own
                            // output flag — no hardcoded tool-name list.
                            // Only the last tool decides stop/continue.
                            last_should_stop = out.should_stop;

                            // Per-tool side-effect callback.
                            if let Some(cb) = &on_tool {
                                cb(&tool_name);
                            }
                            // Completion fires exactly when the terminal
                            // tool runs.
                            if out.should_stop {
                                if let Some(cb) = &on_complete {
                                    cb();
                                }
                            }

                            (true, out.message)
                        }
                        Err(e) => (false, e),
                    }
                }
                Err(e) => (false, e.to_string()),
            };

            results.push((tool_name, ok, output, tc.id.clone()));
        }

        // Push tool results under a short lock.
        {
            let mut session = session_ptr.write().await;
            for (name, ok, output, call_id) in results {
                if let Err(persist_err) =
                    session.push_and_persist(MessageVariant::tool_result_with_id(
                        &name,
                        ok,
                        &output,
                        false, // should_stop only from last tool
                        Some(call_id),
                    ))
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
            }
        }

        // Decide continuation.
        // new_pending: messages that arrived during this LLM call.
        // last_should_stop: set by the last tool's `should_stop` flag
        //   (terminal tools signal it; everything else continues).
        {
            let session = session_ptr.read().await;
            // A tool call breaks any streak of text-only anomalies.
            session.reset_text_only_violations();
            let new_pending = session.has_pending();
            if new_pending || !last_should_stop {
                StepOutcome::Continue
            } else {
                StepOutcome::Complete
            }
        }
    } else {
        // No explicit tool calls -- LLM responded with text only.
        let mode = session_ptr.read().await.mode;

        if mode == SessionMode::Dialogue {
            // Dialogue: text-only is a valid "done, waiting for the user".
            iskin_logger::log!(
                iskin_logger::Level::Debug,
                "[session {}] text response (no tool_calls), stopping",
                sid
            );
            let mut session = session_ptr.write().await;

            if let Some(ref thinking_text) = response.thinking {
                if let Err(persist_err) =
                    session.push_and_persist(MessageVariant::model_thinking(thinking_text.clone()))
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
            }

            if let Err(persist_err) =
                session.push_and_persist(MessageVariant::model_message(response.text.clone()))
            {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }

            let new_pending = session.has_pending();

            if let Err(persist_err) =
                persist_session_to_disk(&session, iskin_config::storage_path())
            {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }
            if new_pending {
                StepOutcome::Continue
            } else {
                StepOutcome::Complete
            }
        } else {
            // Internal session: text-only is an anomaly -- the LLM forgot
            // its terminal tool. Record the reply, then remind it to finish.
            iskin_logger::log!(
                iskin_logger::Level::Warning,
                "[session {}] text response in internal session (anomaly)",
                sid
            );
            let mut session = session_ptr.write().await;

            if let Some(ref thinking_text) = response.thinking {
                if let Err(persist_err) =
                    session.push_and_persist(MessageVariant::model_thinking(thinking_text.clone()))
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
            }

            if let Err(persist_err) =
                session.push_and_persist(MessageVariant::model_message(response.text.clone()))
            {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }

            let violations = session.bump_text_only_violations();
            if let Err(persist_err) =
                persist_session_to_disk(&session, iskin_config::storage_path())
            {
                iskin_logger::log!(
                    iskin_logger::Level::Warning,
                    "[session {sid}] failed to persist transcript: {persist_err}"
                );
            }

            if violations > MAX_TEXT_ONLY_RETRIES {
                iskin_logger::log!(
                    iskin_logger::Level::Error,
                    "[session {}] gave up after {violations} text-only replies",
                    sid
                );
                StepOutcome::Complete
            } else {
                let feedback = "You responded with a plain message, but this session has no user \
                                dialogue. Remember your Goal and continue working until completion. \
                                Call your completion tool to finish."
                    .to_string();
                if let Err(persist_err) =
                    session.push_and_persist(MessageVariant::System { text: feedback })
                {
                    iskin_logger::log!(
                        iskin_logger::Level::Warning,
                        "[session {sid}] failed to persist transcript: {persist_err}"
                    );
                }
                StepOutcome::Continue
            }
        }
    }
}

/// Spawn the one-shot runner for a session that should be working now
/// (Running state with runtime deps present). No-op otherwise.
///
/// Called by `SessionRegistry::insert` so a generation session (created
/// `Running`) starts immediately; a dialogue session (created `Idle`) starts
/// on its first `send_message`.
fn maybe_start_runner(ptr: &Arc<RwLock<Session>>) {
    let (running, handle) = match ptr.try_read() {
        Ok(guard) => (guard.state() == SessionState::Running, guard.handle.clone()),
        Err(_) => return,
    };
    if running {
        if let Some(h) = handle {
            let session_ptr = Arc::clone(ptr);
            h.spawn(async move {
                run_runner(session_ptr).await;
            });
        }
    }
}

/// The one-shot execution loop for a session.
///
/// Runs `run_one_step` until the session completes its work, then atomically
/// transitions to Idle (re-checking for new pending messages under the same
/// lock) and exits. There is exactly one exit point: the `return` after the
/// Idle transition. A new runner is spawned by the next `send_message` or by
/// `insert` for a `Running` session.
async fn run_runner(session_ptr: Arc<RwLock<Session>>) {
    let sid = {
        let s = session_ptr.read().await;
        s.id.0.clone()
    };
    iskin_logger::log!(
        iskin_logger::Level::Debug,
        "[session {}] runner started",
        sid
    );

    // Runtime guard: verify the system prompt contains {TOOLS} before running.
    // Without {TOOLS}, tools are invisible to the LLM and function calling won't work.
    {
        let s = session_ptr.read().await;
        if !s.system_prompt.contains("{TOOLS}") {
            iskin_logger::log!(
                iskin_logger::Level::Error,
                "[session {}] system prompt missing {{TOOLS}} placeholder; tools won't be visible to LLM",
                sid
            );
            s.set_state(SessionState::Idle);
            return;
        }
    }

    loop {
        match run_one_step(&session_ptr).await {
            StepOutcome::Continue => {}
            StepOutcome::Complete => {
                // Single exit point: go idle if nothing new arrived;
                // otherwise loop again to drain the new messages.
                let session = session_ptr.read().await;
                let mut g = session
                    .run_state
                    .lock()
                    .expect_log("run_state mutex poisoned");
                if g.pending_messages.is_empty() {
                    g.state = SessionState::Idle;
                    iskin_logger::log!(
                        iskin_logger::Level::Debug,
                        "[session {}] runner: idle (waiting for next message)",
                        sid
                    );
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(MessageVariant::model_message("").role_prefix(), "Model:");
        assert_eq!(
            MessageVariant::Tool { text: "".into() }.role_prefix(),
            "Tool:"
        );
        assert_eq!(
            MessageVariant::model_thinking("").role_prefix(),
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
            SessionState::Running,
            SessionMode::Dialogue,
        );
        assert_eq!(session.id, SessionId("s1".into()));
        assert_eq!(session.kind, SessionKind::new(SessionKind::CONVERSATION));
        assert_eq!(session.state(), SessionState::Running);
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
            SessionState::Running,
            SessionMode::Internal,
        );

        assert_eq!(
            session.push(MessageVariant::System {
                text: "hello".into()
            }),
            0
        );
        assert_eq!(session.push(MessageVariant::model_message("hi")), 1);
        assert_eq!(session.len(), 2);
        assert_eq!(session.messages[0].index, 0);
        assert_eq!(session.messages[1].index, 1);
    }

    #[test]
    fn session_registry_roundtrip() {
        let reg = SessionRegistry::new();
        let session = Session::new(
            SessionId("s1".into()),
            SessionKind::new(SessionKind::MAIN),
            SessionState::Idle,
            SessionMode::Internal,
        );
        let ptr = reg.insert(session);
        assert!(reg.get(&SessionId("s1".into())).is_some());
        assert!(reg.get(&SessionId("s2".into())).is_none());

        let removed = reg.remove(&SessionId("s1".into()));
        assert!(removed.is_some());
        assert!(reg.get(&SessionId("s1".into())).is_none());

        // ptr still valid -- Arc strong count > 0
        drop(ptr);
    }

    #[test]
    fn registry_len_and_is_empty() {
        let reg = SessionRegistry::new();
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);

        reg.insert(Session::new(
            SessionId("a".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Running,
            SessionMode::Dialogue,
        ));
        assert!(!reg.is_empty());
        assert_eq!(reg.len(), 1);

        reg.insert(Session::new(
            SessionId("b".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Idle,
            SessionMode::Internal,
        ));
        assert_eq!(reg.len(), 2);

        let ids: Vec<String> = reg.ids().into_iter().map(|id| id.0).collect();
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
            SessionState::Running,
            SessionMode::Dialogue,
        );
        session.system_prompt = "You are helpful.".to_string();
        session.push(MessageVariant::System {
            text: "session start".into(),
        });
        session.push(MessageVariant::User {
            text: "hello".into(),
        });
        session.push(MessageVariant::model_message("hi there"));

        persist_session_to_disk(&session, data_dir).expect("persist");

        // Load from disk.
        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);

        let loaded_arc = registry
            .get(&SessionId("test-session".into()))
            .expect("get");
        let loaded = loaded_arc.blocking_read();
        assert_eq!(loaded.id, SessionId("test-session".into()));
        assert_eq!(loaded.kind, SessionKind::new(SessionKind::CONVERSATION));
        assert_eq!(loaded.state(), SessionState::Running);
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
            SessionState::Running,
            SessionMode::Dialogue,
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
            SessionState::Idle,
            SessionMode::Internal,
        );
        session.push(MessageVariant::System {
            text: "done".into(),
        });
        persist_session_to_disk(&session, data_dir).expect("persist");
        assert!(data_dir.join("sessions").join("to-archive").is_dir());

        // Load into registry.
        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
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
        let registry = SessionRegistry::new();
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
            SessionState::Running,
            SessionMode::Internal,
        );
        // Add many messages to exceed any reasonable token budget.
        for i in 0..100 {
            session.push(MessageVariant::model_message(format!(
                    "This is a very verbose message number {i} with lots of padding text to fill up the transcript and make it exceed the token budget for compaction tests"
                )));
        }
        assert_eq!(session.transcript_file_index, 0);

        let compacted = compact_session(&session, 1000); // tiny keep budget -- will compact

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
            SessionState::Idle,
            SessionMode::Dialogue,
        );
        session.system_prompt = "You are a helpful assistant.".to_string();
        session.pinned_data.push(PinnedData {
            kind: PinnedDataKind::Instruction,
            content: "pinned rule".to_string(),
        });
        for i in 0..50 {
            session.push(MessageVariant::model_message(format!("Message {i}")));
        }

        let compacted = compact_session(&session, 500);

        // Identity fields preserved.
        assert_eq!(compacted.id, SessionId("keep-me".into()));
        assert_eq!(compacted.kind, SessionKind::new(SessionKind::CONVERSATION));
        assert_eq!(compacted.state(), SessionState::Idle);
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
            SessionState::Running,
            SessionMode::Internal,
        );
        for i in 0..10 {
            session.push(MessageVariant::model_message(format!("msg {i} with padding to make it longer than one or two chars so the budget triggers compaction")));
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
            SessionState::Running,
            SessionMode::Internal,
        );
        // Add many verbose messages.
        for i in 0..200 {
            session.push(MessageVariant::model_message(format!(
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
            SessionState::Running,
            SessionMode::Dialogue,
        );
        assert!(!session_needs_compaction(&session, 1));
    }

    #[test]
    fn compact_session_with_single_message_does_not_lose_it() {
        let mut session = Session::new(
            SessionId("single".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Running,
            SessionMode::Internal,
        );
        session.push(MessageVariant::Compaction {
            text: "session start".into(),
        });

        // keep_recent_tokens high enough not to compact.
        let compacted = compact_session(&session, 100_000);

        // No messages compacted -- keep_from_idx stays at 0.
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
            SessionState::Running,
            SessionMode::Internal,
        );
        session.push(MessageVariant::Compaction {
            text: "session start".into(),
        });
        for i in 0..50 {
            session.push(MessageVariant::model_message(format!(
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

        // Reload from disk -- should load the latest (compacted) version.
        let registry = SessionRegistry::load_from_disk(data_dir).expect("load");
        assert_eq!(registry.len(), 1);
        let loaded_arc = registry.get(&SessionId("roundtrip".into())).expect("get");
        let loaded = loaded_arc.blocking_read();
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
            SessionState::Running,
            SessionMode::Internal,
        );
        for _ in 0..10 {
            session.push(MessageVariant::model_message("some text"));
        }
        assert!(session.messages_token_estimate() > 0);
    }

    #[test]
    fn messages_token_estimate_is_zero_for_empty_session() {
        let session = Session::new(
            SessionId("empty".into()),
            SessionKind::new(SessionKind::CONVERSATION),
            SessionState::Running,
            SessionMode::Dialogue,
        );
        assert_eq!(session.messages_token_estimate(), 0);
    }

    /// compact_sync must not panic when called from a tokio async context
    /// (it uses try_read/try_write, not blocking_read/blocking_write).
    #[tokio::test]
    async fn compact_sync_does_not_panic_in_async_context() {
        let registry = SessionRegistry::new();
        let mut session = Session::new(
            SessionId("big".into()),
            SessionKind::new(SessionKind::IMPLEMENTATION),
            SessionState::Running,
            SessionMode::Internal,
        );
        // Fill with many messages to ensure it exceeds any token budget.
        for i in 0..200 {
            session.push(MessageVariant::model_message(format!(
                    "This is a very verbose message number {i} with lots of padding text to fill up the transcript"
                )));
        }
        registry.insert(session);

        // Call compact_sync from within a tokio async task -- must not panic.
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
}
