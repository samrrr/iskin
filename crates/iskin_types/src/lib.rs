//! iskin_types -- shared vocabulary of the system.
//!
//! Types and traits used by more than one crate live here. Zero IO, zero logic.
//! Rule: one canonical import path per type.

pub mod action;
pub mod config;
pub mod env;
pub mod goal;
pub mod pinned;
pub mod stream;
pub mod tool;
pub mod traits;

pub use action::{Action, ActionResult, ActionTier, Transition};
pub use config::{FoldersConfig, LayerSettings, Limits, ThinkingLevel};
pub use env::{FileEntry, FileMetadata};
pub use goal::{Goal, GoalId};
pub use pinned::PinnedContext;
pub use tool::{
    ArgumentKind, SessionKind as ToolSessionKind, Tool, ToolArgument, ToolHandler, ToolOutput,
    ToolRegistry, ValidationError, ValidationStage,
};

pub use stream::{
    Assessment, AssessmentAxis, AssessmentLevel, AssessmentResult, DecomposedIntent,
    InboundUserMessage, OutboundAgentMessage, SessionState, StepResult, StreamEvent,
    StreamEventStatus, StreamKind, StreamMessage,
};
pub use traits::{
    IskinError, LlmCaller, LlmMessage, LlmRequest, LlmResponse, LlmRole, ToolCall, ToolCallFunction,
};

/// Unix timestamp, seconds. Facts keep this compact integer form; richer
/// `chrono` timestamps are reserved for the stream model (`stream.rs`).
pub type Timestamp = i64;
