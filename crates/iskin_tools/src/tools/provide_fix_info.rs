//! provide_fix_info tool — records the user's answer to a fix session's question.
//!
//! Non-terminal tool for the Stage 5 dialogue session: it writes the answer into
//! the finding's question sidecar and keeps talking. The Stage 5 code then
//! re-spawns the fix session with the answer as context.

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
        name: "provide_fix_info".into(),
        description: "Record the user's answer to a fix session's question. The \
                      fix session is restarted with this answer. Call this only \
                      after the user has actually decided."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "finding_id".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The finding id the question belongs to.".into(),
            },
            ToolArgument {
                name: "answer".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The user's decision, in enough detail for the fix \
                              session to act without asking again."
                    .into(),
            },
        ],
        handler: Box::new(ProvideFixInfoHandler),
    }
}

struct ProvideFixInfoHandler;

#[async_trait]
impl ToolHandler for ProvideFixInfoHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let finding_id = args["finding_id"]
            .as_str()
            .ok_or("finding_id is required")?;
        let answer = args["answer"].as_str().ok_or("answer is required")?;
        if answer.trim().is_empty() {
            return Err("answer must be non-empty".into());
        }

        let path = questions_dir().join(format!("{finding_id}.json"));
        let raw = tokio::fs::read_to_string(&path).await.map_err(|e| {
            format!(
                "no pending question for finding {finding_id} ({}): {e}",
                path.display()
            )
        })?;
        let mut question: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| format!("{} is malformed: {e}", path.display()))?;

        // Preserve the question, add the answer, and clear any stale `resumed`
        // flag so the Stage 5 code picks this answer up.
        question["answer"] = serde_json::Value::String(answer.to_string());
        question["resumed"] = serde_json::Value::Bool(false);

        let json = serde_json::to_string_pretty(&question).map_err(|e| e.to_string())?;
        tokio::fs::write(&path, json)
            .await
            .map_err(|e| e.to_string())?;

        Ok(ToolOutput::new(format!(
            "answer recorded for finding {finding_id} — the fix session will resume"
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
        questions_dir()
    }

    #[test]
    fn records_answer_into_existing_question() {
        let dir = init_storage();
        std::fs::create_dir_all(&dir).expect("questions dir");
        let path = dir.join("answer_f1.json");
        std::fs::write(
            &path,
            r#"{"finding_id":"answer_f1","question":"which name?","resumed":true}"#,
        )
        .expect("write question");

        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let out = rt
            .block_on(definition().handler.execute(serde_json::json!({
                "finding_id": "answer_f1",
                "answer": "keep session_token"
            })))
            .expect("provide_fix_info should succeed");

        assert!(
            !out.should_stop,
            "the dialogue session must keep running after answering"
        );

        let raw = std::fs::read_to_string(&path).expect("question file");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(value["answer"], "keep session_token");
        assert_eq!(value["question"], "which name?", "question must survive");
        assert_eq!(
            value["resumed"], false,
            "a stale resumed flag must be cleared so the answer is picked up"
        );
    }

    #[test]
    fn errors_when_no_question_pending() {
        let _dir = init_storage();
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let err = rt
            .block_on(definition().handler.execute(serde_json::json!({
                "finding_id": "answer_missing",
                "answer": "whatever"
            })))
            .expect_err("answering a non-existent question must fail");
        assert!(
            err.contains("no pending question"),
            "unexpected error: {err}"
        );
    }
}
