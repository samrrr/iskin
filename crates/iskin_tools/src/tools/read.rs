//! read tool -- reads a file from the filesystem.
//!
//! Returns at most 5000 characters. If the file is larger,
//! the output is truncated with a note. Use `offset` and `limit`
//! to paginate through large files.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

/// Maximum characters returned by a single read. Larger files are truncated.
const MAX_CHARS: usize = 5000;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "read".into(),
        description: "Read a file from the filesystem. Returns at most 5000 chars -- \
                     use offset/limit to paginate large files."
            .into(),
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
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let path_str = args["path"].as_str().ok_or("path is required")?;
        let path = super::paths::resolve(path_str)?;
        let content = tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| e.to_string())?;

        if content.chars().count() <= MAX_CHARS {
            return Ok(ToolOutput::new(content));
        }

        let total = content.chars().count();
        let truncated: String = content.chars().take(MAX_CHARS).collect();
        Ok(ToolOutput::new(format!(
            "{truncated}\n\n--- truncated (shown {MAX_CHARS} of {total} chars) ---"
        )))
    }
}
