//! Tool definitions, registry, and 5-stage validation pipeline.

pub mod registry;
pub mod types;
pub mod validation;

pub use registry::ToolRegistry;
pub use types::{ArgumentKind, SessionKind, Tool, ToolArgument, ToolHandler, ToolOutput};
pub use validation::{ValidationError, ValidationStage};
