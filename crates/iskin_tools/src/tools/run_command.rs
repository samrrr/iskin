//! run_command tool -- executes a shell command.
//!
//! No `cwd` parameter -- if the LLM needs a different working directory,
//! it includes `cd /path &&` in the command string.
//!
//! Returns at most 5000 characters of stdout. Larger output is truncated.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler, ToolOutput};

/// Maximum characters of stdout returned by a single run_command.
const MAX_CHARS: usize = 5000;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "run_command".into(),
        description:
            "Execute a shell command. Use cd /path && command to run in a specific directory."
                .into(),
        arguments: vec![ToolArgument {
            name: "command".into(),
            kind: ArgumentKind::String,
            required: true,
            description: "Shell command to execute. Prefix with cd /path && to change directory."
                .into(),
        }],
        handler: Box::new(RunCommandHandler),
    }
}

struct RunCommandHandler;

#[async_trait]
impl ToolHandler for RunCommandHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<ToolOutput, String> {
        let command = args["command"].as_str().ok_or("command is required")?;
        let output = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .output()
            .await
            .map_err(|e| e.to_string())?;
        let raw = String::from_utf8_lossy(&output.stdout).to_string();

        if raw.chars().count() <= MAX_CHARS {
            return Ok(ToolOutput::new(raw));
        }

        let total = raw.chars().count();
        let truncated: String = raw.chars().take(MAX_CHARS).collect();
        Ok(ToolOutput::new(format!(
            "{truncated}\n\n--- truncated (shown {MAX_CHARS} of {total} chars) ---"
        )))
    }
}
