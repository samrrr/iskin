//! provide_item_info tool — records the user's answer to an impl question.
//!
//! Writes the answer to a sidecar file under `stage_4/answers/`. The Stage 4
//! code later re-queues the matching `need info` item for re-execution with
//! this answer as context.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

/// Directory holding answer sidecars (mirrors `execution::answers_dir`).
fn answers_dir() -> std::path::PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_4")
        .join("answers")
}

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "provide_item_info".into(),
        description: "Record the user's answer to an item that is waiting for \
                     information (status 'need info'). This re-queues the item \
                     for re-execution."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "item_id".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The 3-character item ID (e.g. a3k).".into(),
            },
            ToolArgument {
                name: "answer".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The user's answer to the item's question.".into(),
            },
        ],
        handler: Box::new(ProvideItemInfoHandler),
    }
}

struct ProvideItemInfoHandler;

#[async_trait]
impl ToolHandler for ProvideItemInfoHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let item_id = args["item_id"].as_str().ok_or("item_id is required")?;
        let answer = args["answer"].as_str().ok_or("answer is required")?;
        if answer.trim().is_empty() {
            return Err("answer must be non-empty".into());
        }

        let dir = answers_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        let path = dir.join(format!("{item_id}.json"));
        let payload = serde_json::json!({ "item_id": item_id, "answer": answer });
        let json = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
        tokio::fs::write(&path, json)
            .await
            .map_err(|e| e.to_string())?;

        Ok(ToolOutput::new(format!(
            "recorded answer for item {item_id}"
        )))
    }
}
