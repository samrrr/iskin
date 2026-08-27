//! request_fix tool — the dialogue session delegates a user-requested fix.
//!
//! Non-terminal tool for the Stage 5 dialogue session. The dialogue session
//! never edits code itself: it records the request under `stage_5/requests/`
//! and the Stage 5 code spawns an impl session for it.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

/// Directory holding user fix requests (mirrors `cleanup::requests_dir`).
fn requests_dir() -> std::path::PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_5")
        .join("requests")
}

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "request_fix".into(),
        description: "Delegate a code change the user asked for to a new impl \
                      session. Use this for anything the cleanup report did not \
                      cover: an extra correction, reverting a fix, a rename. You \
                      do not edit code yourself."
            .into(),
        arguments: vec![ToolArgument {
            name: "request".into(),
            kind: ArgumentKind::String,
            required: true,
            description: "What to change, where, and why — specific enough for a \
                          session that has not seen this conversation."
                .into(),
        }],
        handler: Box::new(RequestFixHandler),
    }
}

struct RequestFixHandler;

#[async_trait]
impl ToolHandler for RequestFixHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let request = args["request"].as_str().ok_or("request is required")?;
        if request.trim().is_empty() {
            return Err("request must be non-empty".into());
        }

        let dir = requests_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;

        // Millisecond stamp, with a counter suffix if that name is taken.
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis();
        let mut request_id = format!("req_{stamp}");
        let mut suffix = 1_u32;
        while dir.join(format!("{request_id}.json")).exists() {
            request_id = format!("req_{stamp}_{suffix}");
            suffix += 1;
        }

        let payload = serde_json::json!({ "request_id": request_id, "request": request });
        let json = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
        tokio::fs::write(dir.join(format!("{request_id}.json")), json)
            .await
            .map_err(|e| e.to_string())?;

        Ok(ToolOutput::new(format!(
            "request {request_id} recorded — an impl session will pick it up"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_storage() -> std::path::PathBuf {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        if iskin_config::try_set_storage_path(tmp.path().to_path_buf()) {
            std::mem::forget(tmp);
        }
        requests_dir()
    }

    #[test]
    fn records_request_and_keeps_dialogue_running() {
        let dir = init_storage();
        let rt = tokio::runtime::Runtime::new().expect("runtime");

        let out = rt
            .block_on(definition().handler.execute(serde_json::json!({
                "request": "revert the rename in auth.rs, keep session_token"
            })))
            .expect("request_fix should succeed");

        assert!(
            !out.should_stop,
            "the dialogue session must keep running after delegating"
        );

        let files: Vec<_> = std::fs::read_dir(&dir)
            .expect("requests dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
            .collect();
        let path = files
            .iter()
            .find(|p| {
                std::fs::read_to_string(p)
                    .is_ok_and(|raw| raw.contains("revert the rename in auth.rs"))
            })
            .expect("request file written");

        let raw = std::fs::read_to_string(path).expect("read request");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert!(
            value["request_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("req_")),
            "request_id missing or malformed: {raw}"
        );
        assert!(
            value.get("spawned").is_none(),
            "a fresh request must not be marked spawned"
        );
    }

    #[test]
    fn rejects_blank_request() {
        let _dir = init_storage();
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let err = rt
            .block_on(
                definition()
                    .handler
                    .execute(serde_json::json!({ "request": "  " })),
            )
            .expect_err("blank request must be rejected");
        assert!(err.contains("non-empty"), "unexpected error: {err}");
    }
}
