//! read tool — reads a file from the filesystem.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler};

pub fn definition() -> Tool {
    Tool {
        name: "read".into(),
        description: "Read a file from the filesystem.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to read.".into(),
            },
            ToolArgument {
                name: "offset".into(),
                kind: ArgumentKind::Integer,
                required: false,
                description: "Line offset to start reading from.".into(),
            },
            ToolArgument {
                name: "limit".into(),
                kind: ArgumentKind::Integer,
                required: false,
                description: "Maximum number of lines to read.".into(),
            },
        ],
        handler: Box::new(ReadHandler),
    }
}

struct ReadHandler;

#[async_trait]
impl ToolHandler for ReadHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path is required")?;
        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(content)
    }
}
