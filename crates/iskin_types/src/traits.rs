//! Traits — the seams between crates. `iskin_core` wires implementations together.

use std::path::PathBuf;

use crate::action::{Action, ActionResult};
use crate::config::ThinkingLevel;
use crate::env::{FileEntry, FileMetadata};
use crate::fact::{EntityId, Fact, FactId};
use crate::goal::Goal;
use crate::selection::RankedFacts;
use crate::stream::{StreamId, StreamKind, StreamMessage};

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

/// World-model storage. Implemented by `iskin_memory` (JSON on disk, D3).
pub trait FactStore {
    fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError>;
    fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError>;
    /// All stored facts. The selector scans these to score relevance.
    fn all(&self) -> Result<Vec<Fact>, IskinError>;
    /// Increment the access count of the fact identified by `id`. Used by
    /// the selector to track which facts appear in LLM context ("hot").
    /// No-op if the fact does not exist.
    fn touch(&mut self, id: FactId) -> Result<(), IskinError>;
    // TODO: query by entity / kind / time window, decay refresh,
    // contradiction flagging, "as of" versioned queries.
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

/// One structured message for the LLM API — replaces the flat prompt string.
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
    pub model: String,
    /// Sampling temperature [0.0, 2.0].
    pub temperature: f64,
    /// Maximum tokens in the completion.
    pub max_tokens: u32,
    /// Reasoning-effort level.
    pub thinking: ThinkingLevel,
    /// Nucleus sampling (top-p). `None` = provider default.
    pub top_p: Option<f64>,
    /// Frequency penalty (OpenAI-compatible). `None` = provider default.
    pub frequency_penalty: Option<f64>,
    /// Presence penalty (OpenAI-compatible). `None` = provider default.
    pub presence_penalty: Option<f64>,
    /// Stop sequences. Empty = provider default.
    pub stop_tokens: Vec<String>,
}

impl LlmRequest {
    /// Constructs a minimal request from a single user message, suitable for
    /// tests and places where caller parameters are not yet threaded through.
    /// All optional fields are set to their provider-default sentinel values.
    pub fn from_prompt(prompt: String) -> Self {
        Self {
            messages: vec![LlmMessage {
                role: LlmRole::User,
                content: prompt,
                reasoning_content: None,
            }],
            model: String::new(),
            temperature: 0.0,
            max_tokens: 65536,
            thinking: ThinkingLevel::Off,
            top_p: None,
            frequency_penalty: None,
            presence_penalty: None,
            stop_tokens: Vec::new(),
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
}

/// LLM transport. Implemented by `iskin_llm`.
pub trait LlmCaller {
    fn call(&self, request: LlmRequest) -> Result<LlmResponse, IskinError>;
    // TODO: async (tokio) once the vertical slice works end to end.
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

/// Push-based context selection. Implemented by `iskin_selector`.
pub trait Selector {
    /// Rank non-expired facts from `fact_store` into four lists:
    /// Fresh (recency), Trusted (confidence), Hot (access frequency),
    /// and Best (weighted combination).
    ///
    /// Facts with `valid_until` in the past are never returned. Facts
    /// selected for the `best` list have their access counts bumped via
    /// `FactStore::touch` — that is why `fact_store` is mutable.
    fn select(
        &self,
        goal: &Goal,
        fact_store: &mut dyn FactStore,
        entity_graph: &dyn EntityGraph,
    ) -> Result<RankedFacts, IskinError>;
}

/// A stream — a running component of the IskIn architecture.
/// See `docs/design/stream-model.md`: conversation, main, and implementation sessions.
pub trait Stream: Send {
    /// Returns the stream's unique id.
    fn id(&self) -> StreamId;

    /// Returns the kind (Conversation, MainSession, Implementation).
    fn kind(&self) -> StreamKind;

    /// Send a message to this stream.
    fn send(&mut self, message: StreamMessage) -> Result<(), IskinError>;

    /// Try to receive an outgoing message (non-blocking).
    fn try_recv(&mut self) -> Option<StreamMessage>;

    /// Run one tick of the stream's main loop.
    /// Returns true if the stream has more work to do.
    fn tick(&mut self) -> Result<bool, IskinError>;
}

/// Entity-graph traversal. Implemented by `iskin_memory`.
pub trait EntityGraph {
    /// Entities directly related to `id` by the given relation kind.
    fn related(&self, id: EntityId, relation: &str) -> Result<Vec<EntityId>, IskinError>;
    /// Entities directly connected to `id` by any relation, in either
    /// direction. Used by the selector to expand context over the graph.
    fn neighbors(&self, id: EntityId) -> Result<Vec<EntityId>, IskinError>;
}
