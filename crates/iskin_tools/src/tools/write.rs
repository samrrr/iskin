//! write tool -- writes content to a file.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "write".into(),
        description: "Write content to a file.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to write.".into(),
            },
            ToolArgument {
                name: "content".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Content to write to the file.".into(),
            },
            ToolArgument {
                name: "overwrite".into(),
                kind: ArgumentKind::Boolean,
                required: false,
                description: "Whether to overwrite an existing file. Defaults to false.".into(),
            },
        ],
        handler: Box::new(WriteHandler),
    }
}

struct WriteHandler;

#[async_trait]
impl ToolHandler for WriteHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let path_str = args["path"].as_str().ok_or("path is required")?;
        let content = args["content"].as_str().ok_or("content is required")?;
        let overwrite = args
            .get("overwrite")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !overwrite && std::path::Path::new(path_str).exists() {
            return Err("file exists and overwrite is false".into());
        }
        if let Some(parent) = std::path::Path::new(path_str).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        tokio::fs::write(path_str, content)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ToolOutput::new(format!(
            "wrote {} bytes to {path_str}",
            content.len()
        )))
    }
}
