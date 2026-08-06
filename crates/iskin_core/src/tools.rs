//! Session tool sets. Each session kind gets its own tool set.
//! Stages decide which tools to give their sessions — the registry
//! is generic and knows nothing about session or stage types.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolRegistry};

// ── Tool handlers ─────────────────────────────────────────────────────

struct ReadFile;
#[async_trait]
impl ToolHandler for ReadFile {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path is required")?;
        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(content)
    }
}

struct WriteFile;
#[async_trait]
impl ToolHandler for WriteFile {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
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
        Ok(format!("wrote {} bytes to {path_str}", content.len()))
    }
}

struct RunCommand;
#[async_trait]
impl ToolHandler for RunCommand {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let command = args["command"].as_str().ok_or("command is required")?;
        let output = if let Some(dir) = args.get("cwd").and_then(|v| v.as_str()) {
            tokio::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(dir)
                .output()
                .await
                .map_err(|e| e.to_string())?
        } else {
            tokio::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .output()
                .await
                .map_err(|e| e.to_string())?
        };
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

struct EditFile;
#[async_trait]
impl ToolHandler for EditFile {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path is required")?;
        let edits = args["edits"].as_array().ok_or("edits must be an array")?;
        let mut content = tokio::fs::read_to_string(path)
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
        tokio::fs::write(path, &content)
            .await
            .map_err(|e| e.to_string())?;
        Ok("file edited".into())
    }
}

struct DeleteFile;
#[async_trait]
impl ToolHandler for DeleteFile {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let path = args["path"].as_str().ok_or("path is required")?;
        tokio::fs::remove_file(path)
            .await
            .map_err(|e| e.to_string())?;
        Ok(format!("deleted {path}"))
    }
}

struct ReportToUserHandler;
#[async_trait]
impl ToolHandler for ReportToUserHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let message = args["message"].as_str().unwrap_or("");
        Ok(message.to_string())
    }
}

struct AdvanceFrom0ToNextStageHandler;
#[async_trait]
impl ToolHandler for AdvanceFrom0ToNextStageHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<String, String> {
        Ok("advancing to Stage 1".to_string())
    }
}

struct ImplementationCompleteHandler;
#[async_trait]
impl ToolHandler for ImplementationCompleteHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<String, String> {
        Ok("implementation marked complete".to_string())
    }
}

/// No-op handler for tools that aren't implemented yet (send_message, create_plan,
/// spawn_impl, sleep).
struct NoopHandler;
#[async_trait]
impl ToolHandler for NoopHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<String, String> {
        Ok("not implemented".to_string())
    }
}

// ── Tool sets ─────────────────────────────────────────────────────────

pub fn conversation_toolset() -> ToolRegistry {
    let mut reg = base_toolset();
    reg.register(Tool {
        name: "report_to_user".into(),
        description: "Send a message to the user. Set wait=true when you need an answer, \
                     wait=false when you are just informing and will continue working."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "message".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The message to send to the user.".into(),
            },
            ToolArgument {
                name: "wait".into(),
                kind: ArgumentKind::Boolean,
                required: true,
                description: "true: wait for user reply. false: continue working.".into(),
            },
        ],
        handler: Box::new(ReportToUserHandler),
    });
    reg.register(Tool {
        name: "advance_from_0_to_next_stage".into(),
        description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                     Call this when the user indicates they are satisfied with the plan. \
                     The current plan.md will be saved and execution will proceed to the next stage.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Brief summary of the plan being advanced".to_string(),
        }],
        handler: Box::new(AdvanceFrom0ToNextStageHandler),
    });
    reg
}

pub fn impl_toolset() -> ToolRegistry {
    let mut reg = base_toolset();
    reg.register(Tool {
        name: "report_to_user".into(),
        description: "Send a message to the user. Set wait=true when you need an answer, \
                     wait=false when you are just informing and will continue working."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "message".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The message to send to the user.".into(),
            },
            ToolArgument {
                name: "wait".into(),
                kind: ArgumentKind::Boolean,
                required: true,
                description: "true: wait for user reply. false: continue working.".into(),
            },
        ],
        handler: Box::new(ReportToUserHandler),
    });
    reg.register(Tool {
        name: "implementation_complete".into(),
        description: "Signal that the implementation is complete.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Summary of what was done".to_string(),
        }],
        handler: Box::new(ImplementationCompleteHandler),
    });
    reg
}

pub fn main_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Tool {
        name: "send_message".into(),
        description: "Send a message to another session.".into(),
        arguments: vec![
            ToolArgument {
                name: "target".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Target session identifier.".into(),
            },
            ToolArgument {
                name: "text".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The message body.".into(),
            },
        ],
        handler: Box::new(NoopHandler),
    });
    reg.register(Tool {
        name: "create_plan".into(),
        description: "Create a goal plan.".into(),
        arguments: vec![ToolArgument {
            name: "goal".into(),
            kind: ArgumentKind::String,
            required: true,
            description: "Goal description for the plan.".into(),
        }],
        handler: Box::new(NoopHandler),
    });
    reg.register(Tool {
        name: "spawn_impl".into(),
        description: "Spawn an implementation sub-agent.".into(),
        arguments: vec![
            ToolArgument {
                name: "goal".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Goal description for the sub-agent.".into(),
            },
            ToolArgument {
                name: "files".into(),
                kind: ArgumentKind::Json,
                required: false,
                description: "Optional list of file paths the sub-agent should work with.".into(),
            },
        ],
        handler: Box::new(NoopHandler),
    });
    reg.register(Tool {
        name: "sleep".into(),
        description: "Pause execution for a number of seconds.".into(),
        arguments: vec![ToolArgument {
            name: "seconds".into(),
            kind: ArgumentKind::Integer,
            required: true,
            description: "Number of seconds to sleep.".into(),
        }],
        handler: Box::new(NoopHandler),
    });
    reg
}

/// Basic tools available to EVERY session per docs/specs/tools/tools.md §3.2.
pub fn base_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Tool {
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
        handler: Box::new(ReadFile),
    });
    reg.register(Tool {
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
        handler: Box::new(WriteFile),
    });
    reg.register(Tool {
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
        handler: Box::new(EditFile),
    });
    reg.register(Tool {
        name: "delete".into(),
        description: "Delete a file.".into(),
        arguments: vec![ToolArgument {
            name: "path".into(),
            kind: ArgumentKind::Path,
            required: true,
            description: "Path to the file to delete.".into(),
        }],
        handler: Box::new(DeleteFile),
    });
    reg.register(Tool {
        name: "run_command".into(),
        description: "Execute a shell command.".into(),
        arguments: vec![
            ToolArgument {
                name: "command".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Shell command to execute.".into(),
            },
            ToolArgument {
                name: "cwd".into(),
                kind: ArgumentKind::Path,
                required: false,
                description: "Working directory for the command.".into(),
            },
        ],
        handler: Box::new(RunCommand),
    });
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_has_report_and_advance() {
        let reg = conversation_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 7);
        assert!(names.contains(&"report_to_user"));
        assert!(names.contains(&"advance_from_0_to_next_stage"));
    }

    #[test]
    fn main_has_four_tools() {
        let reg = main_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 4);
        assert!(names.contains(&"send_message"));
        assert!(names.contains(&"create_plan"));
        assert!(names.contains(&"spawn_impl"));
        assert!(names.contains(&"sleep"));
    }

    #[test]
    fn impl_has_seven_tools() {
        let reg = impl_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 7);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"delete"));
        assert!(names.contains(&"run_command"));
        assert!(names.contains(&"report_to_user"));
        assert!(names.contains(&"implementation_complete"));
    }

    #[test]
    fn base_toolset_has_real_handlers() {
        let reg = base_toolset();
        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
        // Verify handler is set by checking it doesn't return the stub error.
        for tool in reg.iter() {
            let result = rt.block_on(tool.handler.execute(serde_json::json!({})));
            // real handlers should not return the stub error message
            let err_msg = result.expect_err("handler should error with missing args");
            assert_ne!(
                err_msg,
                "tool handler not set (deserialized or cloned Tool has no handler)"
            );
        }
    }
}
