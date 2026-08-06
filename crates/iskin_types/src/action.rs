//! Actions, their results, and typed state transitions (L4).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A single edit operation: replace `old_text` with `new_text` in a file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EditItem {
    pub old_text: String,
    pub new_text: String,
}

/// An action the agent can take. Executed by `iskin_tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Read a file. `offset`/`limit` are optional line-based controls.
    Read {
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    /// Write content to a file. Fails if file exists and `overwrite` is not true.
    Write {
        path: String,
        content: String,
        overwrite: Option<bool>,
    },
    /// Targeted text replacements in an existing file. Each `old_text` must be unique.
    Edit { path: String, edits: Vec<EditItem> },
    /// Execute a shell command with optional working directory.
    RunCommand {
        command: String,
        cwd: Option<String>,
    },
    /// Delete a file (filesystem trash). Fails if file doesn't exist.
    Delete { path: String },
    /// Send a report to the main session.
    /// Conversation sessions use `kind_or_status` = "new_task" | "modify_current".
    /// Impl sessions use `kind_or_status` = "solved" | "need_info" | "failed".
    ReportToMain {
        kind_or_status: String,
        text: String,
    },
    /// Send a message. `target` = "user" or a session_id. MAIN SESSION ONLY.
    SendMessage { target: String, text: String },
    /// Create a plan from an intent. MAIN SESSION ONLY.
    CreatePlan { goal: String },
    /// Spawn an implementation session. MAIN SESSION ONLY.
    SpawnImpl {
        goal: String,
        files: Option<Vec<String>>,
    },
    /// Pause execution. Range: 1-300 seconds. MAIN SESSION ONLY.
    Sleep { seconds: u64 },
}

/// How destructive an action is -- drives the two-level confirmation flow
/// (plan-model.md: "Destructive Action Confirmation").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionTier {
    /// Read-only operations -- never ask for confirmation.
    Safe,
    /// Mutations inside the workspace (e.g. single Write within
    /// workspace root) -- plan-level confirmation is enough.
    DestructiveLocal,
    /// Shell commands, bulk operations, writes outside workspace --
    /// requires per-action confirmation at the Tools level.
    DestructiveSuspicious,
}

impl Action {
    /// Return the base tier of this action. The final tier may be upgraded
    /// by the [`ToolExecutor`] (e.g. a `Write` whose resolved path
    /// escapes the workspace root becomes `DestructiveSuspicious`).
    pub fn tier(&self) -> ActionTier {
        match self {
            Action::Read { .. }
            | Action::Delete { .. }
            | Action::ReportToMain { .. }
            | Action::SendMessage { .. }
            | Action::CreatePlan { .. }
            | Action::SpawnImpl { .. }
            | Action::Sleep { .. } => ActionTier::Safe,
            Action::Write { .. } | Action::Edit { .. } => ActionTier::DestructiveLocal,
            Action::RunCommand { .. } => ActionTier::DestructiveSuspicious,
        }
    }
}

/// Result of executing an `Action`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionResult {
    /// Content of the file that was read.
    Read(String),
    /// Number of bytes written to the file.
    Write(usize),
    /// Summary of edits performed.
    Edit(String),
    /// stdout, stderr, exit code, and optional output file path from a command.
    /// When stdout exceeds 10 sentences, it is truncated here and the full
    /// output is saved to `output_file`.
    CommandRun {
        stdout: String,
        stderr: String,
        exit_code: i32,
        output_file: Option<PathBuf>,
    },
    /// File was deleted.
    Delete,
    /// Report sent to the main session.
    ReportToMain(String),
    /// A message was sent to another session.
    SendMessage(String),
    /// A plan was created.
    CreatePlan(String),
    /// An implementation session was spawned.
    SpawnImpl(String),
    /// Sleep executed.
    Sleep(String),
    /// The action was NOT executed -- the [`ToolExecutor`] classified it as
    /// `DestructiveSuspicious` and returned this instead. The implementation session
    /// escalates to the main session, which shows the [`reason`] to the user and
    /// waits for confirmation before retrying.
    ConfirmationRequired {
        /// The action that was blocked.
        action: Action,
        /// Human-readable reason for requiring confirmation.
        reason: String,
    },
}

impl ActionResult {
    /// Whether the action completed successfully.
    pub fn is_success(&self) -> bool {
        match self {
            Self::Read(_) | Self::Write(_) | Self::Edit(_) | Self::Delete => true,
            Self::ReportToMain(_) | Self::SendMessage(_) => true,
            Self::CreatePlan(_) | Self::SpawnImpl(_) | Self::Sleep(_) => true,
            Self::CommandRun { exit_code, .. } => *exit_code == 0,
            Self::ConfirmationRequired { .. } => false,
        }
    }

    /// Human-readable summary of the result for logging and recording.
    pub fn summary(&self) -> String {
        match self {
            Self::Read(content) => content.clone(),
            Self::Write(bytes) => format!("wrote {bytes} bytes"),
            Self::Edit(summary) => summary.clone(),
            Self::CommandRun { stdout, stderr, .. } => {
                if stderr.is_empty() {
                    stdout.clone()
                } else {
                    format!("{stdout}\n{stderr}")
                }
            }
            Self::Delete => "file deleted".to_string(),
            Self::ReportToMain(text) => text.clone(),
            Self::SendMessage(text) => text.clone(),
            Self::CreatePlan(text) => text.clone(),
            Self::SpawnImpl(text) => text.clone(),
            Self::Sleep(text) => text.clone(),
            Self::ConfirmationRequired { reason, .. } => {
                format!("confirmation required: {reason}")
            }
        }
    }
}

/// LLM output as a typed state transition: chosen action + expected new state.
/// The expected state enables verification by monitors (expected vs. actual).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub action: Action,
    /// What the world should look like after the action succeeds.
    pub expected_state: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── ActionTier ────────────────────────────────────────────────────

    #[test]
    fn read_is_safe() {
        let action = Action::Read {
            path: "src/main.rs".into(),
            offset: None,
            limit: None,
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn delete_is_safe() {
        let action = Action::Delete { path: "src".into() };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn report_to_main_is_safe() {
        let action = Action::ReportToMain {
            kind_or_status: "solved".into(),
            text: "done".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn send_message_is_safe() {
        let action = Action::SendMessage {
            target: "main".into(),
            text: "need help".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn write_is_destructive_local() {
        let action = Action::Write {
            path: "src/main.rs".into(),
            content: "fn main() {}".into(),
            overwrite: None,
        };
        assert_eq!(action.tier(), ActionTier::DestructiveLocal);
    }

    #[test]
    fn edit_is_destructive_local() {
        let action = Action::Edit {
            path: "src/main.rs".into(),
            edits: vec![EditItem {
                old_text: "hello".into(),
                new_text: "world".into(),
            }],
        };
        assert_eq!(action.tier(), ActionTier::DestructiveLocal);
    }

    #[test]
    fn run_command_is_destructive_suspicious() {
        let action = Action::RunCommand {
            command: "rm -rf /".into(),
            cwd: None,
        };
        assert_eq!(action.tier(), ActionTier::DestructiveSuspicious);
    }

    #[test]
    fn action_tier_serde_roundtrip() {
        let tiers = [
            ActionTier::Safe,
            ActionTier::DestructiveLocal,
            ActionTier::DestructiveSuspicious,
        ];
        for tier in tiers {
            let json = serde_json::to_string(&tier).unwrap();
            let back: ActionTier = serde_json::from_str(&json).unwrap();
            assert_eq!(tier, back);
        }
    }

    // ── ConfirmationRequired ──────────────────────────────────────────

    #[test]
    fn confirmation_required_is_not_success() {
        let result = ActionResult::ConfirmationRequired {
            action: Action::RunCommand {
                command: "rm file".into(),
                cwd: None,
            },
            reason: "destructive command".into(),
        };
        assert!(!result.is_success());
    }

    #[test]
    fn confirmation_required_summary_includes_reason() {
        let result = ActionResult::ConfirmationRequired {
            action: Action::RunCommand {
                command: "rm file".into(),
                cwd: None,
            },
            reason: "destructive command".into(),
        };
        let summary = result.summary();
        assert!(summary.contains("confirmation required"));
        assert!(summary.contains("destructive command"));
    }

    #[test]
    fn confirmation_required_serde_roundtrip() {
        let result = ActionResult::ConfirmationRequired {
            action: Action::RunCommand {
                command: "rm file".into(),
                cwd: None,
            },
            reason: "destructive command".into(),
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: ActionResult = serde_json::from_str(&json).unwrap();
        assert_eq!(result, back);
    }

    // ── Action serde ─────────────────────────────────────────────────

    #[test]
    fn action_serde_roundtrip_all() {
        let actions = [
            Action::Read {
                path: "f.txt".into(),
                offset: None,
                limit: None,
            },
            Action::Write {
                path: "o.txt".into(),
                content: "data".into(),
                overwrite: None,
            },
            Action::Edit {
                path: "e.txt".into(),
                edits: vec![EditItem {
                    old_text: "old".into(),
                    new_text: "new".into(),
                }],
            },
            Action::RunCommand {
                command: "echo ok".into(),
                cwd: None,
            },
            Action::Delete {
                path: "del.txt".into(),
            },
            Action::ReportToMain {
                kind_or_status: "solved".into(),
                text: "completed".into(),
            },
            Action::SendMessage {
                target: "main".into(),
                text: "need clarification".into(),
            },
            Action::CreatePlan {
                goal: "build foo".into(),
            },
            Action::SpawnImpl {
                goal: "build foo".into(),
                files: None,
            },
            Action::Sleep { seconds: 5 },
        ];
        for action in actions {
            let json = serde_json::to_string(&action).unwrap();
            let back: Action = serde_json::from_str(&json).unwrap();
            assert_eq!(action, back);
        }
    }
}
