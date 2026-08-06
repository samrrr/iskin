//! run_command tool — executes a shell command.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler};

pub fn definition() -> Tool {
    Tool {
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
        handler: Box::new(RunCommandHandler),
    }
}

struct RunCommandHandler;

#[async_trait]
impl ToolHandler for RunCommandHandler {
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
