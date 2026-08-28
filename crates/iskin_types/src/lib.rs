//! iskin_types -- shared vocabulary of the system.
//!
//! Types and traits used by more than one crate live here. Zero IO, zero logic.
//! Rule: one canonical import path per type.

pub mod config;
pub mod env;
pub mod stream;
pub mod tool;
pub mod traits;

pub use config::{FoldersConfig, LayerSettings, ThinkingLevel};
pub use env::{FileEntry, FileMetadata};
pub use tool::{
    ArgumentKind, SessionKind as ToolSessionKind, Tool, ToolArgument, ToolHandler, ToolOutput,
    ToolRegistry, ValidationError, ValidationStage,
};

pub use stream::{SessionState, StreamEvent, StreamEventStatus};
pub use traits::{
    IskinError, LlmCaller, LlmMessage, LlmRequest, LlmResponse, LlmRole, ToolCall, ToolCallFunction,
};
