//! need_info tool — a fix session escalates an ambiguous finding to the user.
//!
//! Terminal tool for Stage 5 fix sessions. Instead of guessing, the session
//! writes its question to a sidecar under `stage_5/questions/` and stops. The
//! Stage 5 code relays the question to the dialogue session, which asks the
//! user; once the answer is recorded the fix session is re-spawned with it.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

/// Directory holding question sidecars (mirrors `cleanup::questions_dir`).
fn questions_dir() -> std::path::PathBuf {
    iskin_config::storage_path()
        .join("state")
        .join("plan")
        .join("stage_5")
        .join("questions")
}

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "need_info".into(),
        description: "Ask the user a question instead of applying the fix. Use \
                      this when the correct fix is ambiguous — when you cannot \
                      tell which version is right, whether code is really \
                      unused, or what the original intent was. This ends your \
                      session; you will be restarted with the user's answer."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "finding_id".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The `id` of the finding you were assigned.".into(),
            },
            ToolArgument {
                name: "question".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The question for the user. State the options you \
                              see and what you need decided."
                    .into(),
            },
        ],
        handler: Box::new(NeedInfoHandler),
    }
}

struct NeedInfoHandler;

#[async_trait]
impl ToolHandler for NeedInfoHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let finding_id = args["finding_id"]
            .as_str()
            .ok_or("finding_id is required")?;
        let question = args["question"].as_str().ok_or("question is required")?;
        if question.trim().is_empty() {
            return Err("question must be non-empty".into());
        }

        let dir = questions_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        let payload = serde_json::json!({ "finding_id": finding_id, "question": question });
        let json = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
        tokio::fs::write(dir.join(format!("{finding_id}.json")), json)
            .await
            .map_err(|e| e.to_string())?;

        Ok(ToolOutput::terminal(format!(
            "question recorded for finding {finding_id} — waiting for the user"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The process-global storage path is a `OnceCell`: whoever sets it first
    /// wins, so read the effective questions dir back instead of assuming our
    /// temp dir won.
    fn init_storage() -> std::path::PathBuf {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        if iskin_config::try_set_storage_path(tmp.path().to_path_buf()) {
            // Ours won: keep it alive for the rest of the process.
            std::mem::forget(tmp);
        }
        questions_dir()
    }

    #[test]
    fn writes_question_and_is_terminal() {
        let dir = init_storage();
        let rt = tokio::runtime::Runtime::new().expect("runtime");

        let out = rt
            .block_on(definition().handler.execute(serde_json::json!({
                "finding_id": "need_info_f1",
                "question": "auth.rs or middleware.rs — which name is right?"
            })))
            .expect("need_info should succeed");

        assert!(out.should_stop, "need_info must end the fix session");

        let raw = std::fs::read_to_string(dir.join("need_info_f1.json")).expect("question file");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(value["finding_id"], "need_info_f1");
        assert!(
            value["question"]
                .as_str()
                .is_some_and(|q| q.contains("middleware.rs")),
            "question not recorded: {raw}"
        );
        assert!(value.get("answer").is_none(), "answer must start absent");
    }

    #[test]
    fn rejects_blank_question() {
        let _dir = init_storage();
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let err = rt
            .block_on(definition().handler.execute(serde_json::json!({
                "finding_id": "need_info_f2",
                "question": "   "
            })))
            .expect_err("blank question must be rejected");
        assert!(err.contains("non-empty"), "unexpected error: {err}");
    }
}
