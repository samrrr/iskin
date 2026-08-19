//! Traits -- the seams between crates. `iskin_core` wires implementations together.

use std::path::PathBuf;

use crate::action::{Action, ActionResult};
use crate::config::ThinkingLevel;
use crate::env::{FileEntry, FileMetadata};
use crate::fact::{EntityId, Fact};

/// Errors shared by the trait boundaries.
/// TODO: split into per-boundary error types once the shapes are clear.
#[derive(Debug, thiserror::Error)]
pub enum IskinError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("llm error: {0}")]
    Llm(String),
    /// The LLM API is unavailable after exhausting all retries.
    /// Carries a human-readable message; the system should halt
    /// and wait for manual intervention.
    #[error("LLM unavailable: {0}")]
    Unavailable(String),
    #[error("environment error: {0}")]
    Env(String),
    #[error("tool error: {0}")]
    Tool(String),
}

// ── Structured LLM messages ──────────────────────────────────────────────

/// Role in a structured LLM message (mapped to DeepSeek/OpenAI wire format).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmRole {
    System,
    User,
    Assistant,
    Tool,
}

/// One structured message for the LLM API -- replaces the flat prompt string.
///
/// Maps directly to the DeepSeek/OpenAI `messages` array wire format.
/// `reasoning_content` is preserved across turns for thinking-mode streams:
/// DeepSeek requires it back for every assistant message or multi-turn
/// requests fail with HTTP 400.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LlmMessage {
    pub role: LlmRole,
    pub content: String,
    /// Reasoning/thinking tokens (DeepSeek `reasoning_content`).
    /// MUST be sent back for every assistant message in thinking mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Tool calls made by the assistant (function calling).
    /// Populated from the LLM response and preserved for multi-turn context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Tool call ID for `role: "tool"` messages -- links a tool result
    /// back to the assistant's tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool name for `role: "tool"` messages -- identifies which tool
    /// produced this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl LlmMessage {
    /// Construct a `system`-role message.
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: LlmRole::System,
            content: content.into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct a `user`-role message.
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: LlmRole::User,
            content: content.into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct an `assistant`-role message with optional tool calls.
    pub fn assistant(content: impl Into<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self {
            role: LlmRole::Assistant,
            content: content.into(),
            reasoning_content: None,
            tool_calls,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct a `tool`-role message (tool execution result).
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: LlmRole::Tool,
            content: content.into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
        }
    }
}

// ── LlmRequest / LlmResponse ─────────────────────────────────────────────

/// A request to the LLM. Transport-level: `iskin_llm` does not interpret it.
///
/// Contains every parameter that affects the response for cache-key purposes.
/// Callers should populate these from their [`LayerSettings`](crate::config::LayerSettings)
/// when available.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LlmRequest {
    /// Structured message array (system prompt + user + assistant + tool results).
    /// Replaces the old flat `prompt: String`.
    pub messages: Vec<LlmMessage>,
    /// Model name (e.g. "deepseek-chat", "deepseek-reasoner").
    /// Empty string = not set -- fall back to the injected
    /// [`LayerSettings`](crate::config::LayerSettings) model.
    pub model: String,
    /// Sampling temperature [0.0, 2.0]. `None` = use the injected
    /// [`LayerSettings`](crate::config::LayerSettings) temperature.
    pub temperature: Option<f64>,
    /// Maximum tokens in the completion.
    pub max_tokens: u32,
    /// Reasoning-effort level. `None` = use the injected
    /// [`LayerSettings`](crate::config::LayerSettings) thinking level.
    pub thinking: Option<ThinkingLevel>,
    /// Nucleus sampling (top-p). `None` = provider default.
    pub top_p: Option<f64>,
    /// Frequency penalty (OpenAI-compatible). `None` = provider default.
    pub frequency_penalty: Option<f64>,
    /// Presence penalty (OpenAI-compatible). `None` = provider default.
    pub presence_penalty: Option<f64>,
    /// Stop sequences. Empty = provider default.
    pub stop_tokens: Vec<String>,
    /// Tool definitions for function calling (OpenAI-compatible format).
    /// When `Some`, the LLM may respond with `tool_calls` instead of text.
    /// When `None`, the LLM responds with plain text only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<serde_json::Value>>,
}

impl LlmRequest {
    /// Constructs a minimal request from a single user message. Model,
    /// temperature and thinking are left unset (`None` / empty model string)
    /// so the transport falls back to the injected [`LayerSettings`]; any of
    /// these can be overridden per-call. Suitable for tests and callers that
    /// don't need per-call parameter control.
    pub fn from_prompt(prompt: String) -> Self {
        Self {
            messages: vec![LlmMessage {
                role: LlmRole::User,
                content: prompt,
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
            }],
            model: String::new(),
            temperature: None,
            max_tokens: 65536,
            thinking: None,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            stop_tokens: Vec::new(),
            tools: None,
        }
    }
}

/// Raw LLM response. Typed parsing (into `Transition` etc.) happens upstream.
#[derive(Debug, Clone, Default)]
pub struct LlmResponse {
    pub text: String,
    /// Reasoning/thinking tokens the model produced before the answer
    /// (DeepSeek `reasoning_content`). `None` when the model or transport
    /// does not expose reasoning output.
    pub thinking: Option<String>,
    /// Tool calls the model requested (function calling).
    /// When present, these should be executed and results fed back
    /// to the LLM as `role: "tool"` messages.
    pub tool_calls: Vec<ToolCall>,
}

// ── Function calling types ───────────────────────────────────────────────

/// A tool call requested by the LLM (OpenAI/DeepSeek function calling format).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    /// Unique identifier for this tool call (e.g. "call_abc123").
    pub id: String,
    /// Always "function" in the OpenAI-compatible format.
    #[serde(rename = "type")]
    pub call_type: String,
    /// The function being called.
    pub function: ToolCallFunction,
}

/// The function details within a [`ToolCall`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCallFunction {
    /// Name of the tool/function to call.
    pub name: String,
    /// JSON-encoded arguments string (e.g. `{"path": "src/main.rs"}`).
    /// Must be parsed as JSON separately.
    pub arguments: String,
}

/// LLM transport. Implemented by `iskin_llm`.
#[async_trait::async_trait]
pub trait LlmCaller {
    async fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError>;
}

/// Environment observer. Implemented by `iskin_env`. Read-only.
pub trait Environment {
    /// Snapshot the environment as facts (files, system, installed programs).
    fn observe(&self) -> Result<Vec<Fact>, IskinError>;

    /// Read a file within the workspace, truncated to `max_bytes` at a character boundary.
    fn read_file(&self, path: &str, max_bytes: usize) -> Result<String, IskinError>;

    /// List entries in a directory within the workspace.
    fn list_directory(&self, path: &str) -> Result<Vec<FileEntry>, IskinError>;

    /// Check whether a path exists within the workspace.
    /// Returns `false` for paths that escape the workspace root or cannot be resolved.
    fn file_exists(&self, path: &str) -> bool;

    /// Get metadata for a file or directory within the workspace.
    fn file_metadata(&self, path: &str) -> Result<FileMetadata, IskinError>;

    /// Resolve a relative path against the workspace root, verifying it stays
    /// within bounds. Returns the canonical absolute path, or an error if the
    /// path escapes the workspace.
    fn resolve_safe(&self, relative_path: &str) -> Result<PathBuf, IskinError>;

    /// The workspace root directory.
    fn workspace_root(&self) -> &PathBuf;
}

/// Action executor. Implemented by `iskin_tools`. All mutations go through here.
pub trait ToolExecutor {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError>;
}

/// Entity-graph traversal. Implemented by `iskin_memory`.
pub trait EntityGraph {
    /// Entities directly related to `id` by the given relation kind.
    fn related(&self, id: EntityId, relation: &str) -> Result<Vec<EntityId>, IskinError>;
    /// Entities directly connected to `id` by any relation, in either
    /// direction. Used by the selector to expand context over the graph.
    fn neighbors(&self, id: EntityId) -> Result<Vec<EntityId>, IskinError>;
}
