//! edit tool -- edit a file by replacing exact text.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "edit".into(),
        description: "Edit a file by replacing exact text.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to edit.".into(),
            },
            ToolArgument {
                name: "edits".into(),
                kind: ArgumentKind::Json,
                required: true,
                description:
                    "Array of edit operations, each with 'old_text' and 'new_text' fields.".into(),
            },
        ],
        handler: Box::new(EditHandler),
    }
}

struct EditHandler;

#[async_trait]
impl ToolHandler for EditHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let path_str = args["path"].as_str().ok_or("path is required")?;
        let edits = args["edits"].as_array().ok_or("edits must be an array")?;
        let path = super::paths::resolve(path_str)?;
        let mut content = tokio::fs::read_to_string(&path)
            .await
            .map_err(|e| e.to_string())?;
        for edit in edits {
            let old = edit["old_text"].as_str().ok_or("old_text is required")?;
            let new = edit["new_text"].as_str().ok_or("new_text is required")?;
            if let Some(pos) = content.find(old) {
                content.replace_range(pos..pos + old.len(), new);
            } else {
                return Err(format!("old_text not found: {old}"));
            }
        }
        tokio::fs::write(&path, &content)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ToolOutput::new("file edited"))
    }
}
