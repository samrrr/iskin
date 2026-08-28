//! delete tool -- deletes a file.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "delete".into(),
        description: "Delete a file.".into(),
        arguments: vec![ToolArgument {
            name: "path".into(),
            kind: ArgumentKind::Path,
            required: true,
            description: "Path to the file to delete.".into(),
        }],
        handler: Box::new(DeleteHandler),
    }
}

struct DeleteHandler;

#[async_trait]
impl ToolHandler for DeleteHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let path_str = args["path"].as_str().ok_or("path is required")?;
        let path = super::paths::resolve(path_str)?;
        tokio::fs::remove_file(&path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ToolOutput::new(format!("deleted {path_str}")))
    }
}
