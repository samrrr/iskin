//! No-op handler for tools that aren't implemented yet.

use async_trait::async_trait;
use iskin_types::tool::{ToolHandler, ToolOutput};

pub(crate) struct NoopHandler;

#[async_trait]
impl ToolHandler for NoopHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        Ok(ToolOutput::new("not implemented"))
    }
}
