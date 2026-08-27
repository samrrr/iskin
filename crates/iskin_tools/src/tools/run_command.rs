//! run_command tool -- executes a shell command.
//!
//! No `cwd` parameter -- if the LLM needs a different working directory,
//! it includes `cd /path &&` in the command string.
//!
//! Returns at most 5000 characters of stdout. Larger output is truncated.
//!
//! Refuses to run when `allow_shell_commands` is false in
//! `storage/config/api.json` (see `iskin_config::shell_allowed`).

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
        if !iskin_config::shell_allowed() {
            return Err("run_command is disabled (allow_shell_commands = false in \
                        storage/config/api.json). Set it to true to enable shell access."
                .into());
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate is what `allow_shell_commands: false` buys: the handler refuses
    /// before spawning anything. This test owns the shell OnceLock for the
    /// whole `iskin_tools` test binary, so it both sets and asserts here.
    #[test]
    fn refuses_to_run_when_shell_is_disabled() {
        assert!(
            iskin_config::try_set_shell_allowed(false),
            "no other test may set the shell policy"
        );

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let err = rt
            .block_on(RunCommandHandler.execute(serde_json::json!({"command": "echo hi"})))
            .expect_err("a disabled shell must refuse");
        assert!(err.contains("allow_shell_commands"), "err: {err}");
    }
}
