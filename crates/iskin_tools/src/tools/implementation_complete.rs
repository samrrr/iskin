//! implementation_complete tool -- signals that implementation is finished.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "implementation_complete".into(),
        description: "Signal that the implementation is complete.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Summary of what was done".to_string(),
        }],
        handler: Box::new(ImplementationCompleteHandler),
    }
}

struct ImplementationCompleteHandler;

#[async_trait]
impl ToolHandler for ImplementationCompleteHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::terminal("implementation marked complete"))
    }
}
