//! Actions, their results, and typed state transitions (L4).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::env::FileEntry;

/// An action the agent can take. Executed by `iskin_tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        content: String,
    },
    ListDirectory {
        path: String,
    },
    RunCommand {
        command: String,
    },
    // ── Termination actions ──
    /// Task solved successfully. The `summary` describes what was done.
    TaskSolved {
        summary: String,
    },
    /// Cannot proceed — missing data or unclear instructions.
    /// The `question` is shown to the user via escalation.
    InsufficientData {
        question: String,
    },
    /// Tried and failed. The `reason` explains why.
    TaskFailed {
        reason: String,
    },
    /// Send a message to another session. The transport mechanism is an
    /// implementation detail — from the stream's perspective this is a tool call.
    SendMessage {
        /// Target session: "main", "conversation", or "impl:<uuid>".
        target: String,
        text: String,
    },
}

/// How destructive an action is — drives the two-level confirmation flow
/// (plan-model.md: "Destructive Action Confirmation").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionTier {
    /// Read-only operations — never ask for confirmation.
    Safe,
    /// Mutations inside the workspace (e.g. single WriteFile within
    /// workspace root) — plan-level confirmation is enough.
    DestructiveLocal,
    /// Shell commands, bulk operations, writes outside workspace —
    /// requires per-action confirmation at the Tools level.
    DestructiveSuspicious,
}

impl Action {
    /// Return the base tier of this action. The final tier may be upgraded
    /// by the [`ToolExecutor`] (e.g. a `WriteFile` whose resolved path
    /// escapes the workspace root becomes `DestructiveSuspicious`).
    pub fn tier(&self) -> ActionTier {
        match self {
            Action::ReadFile { .. }
            | Action::ListDirectory { .. }
            | Action::TaskSolved { .. }
            | Action::InsufficientData { .. }
            | Action::TaskFailed { .. }
            | Action::SendMessage { .. } => ActionTier::Safe,
            Action::WriteFile { .. } => ActionTier::DestructiveLocal,
            Action::RunCommand { .. } => ActionTier::DestructiveSuspicious,
        }
    }
}

/// Result of executing an `Action`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ActionResult {
    /// Content of the file that was read.
    ReadFile(String),
    /// Number of bytes written to the file.
    WriteFile(usize),
    /// Directory listing entries.
    ListDirectory(Vec<FileEntry>),
    /// stdout, stderr, exit code, and optional output file path from a command.
    /// When stdout exceeds 10 sentences, it is truncated here and the full
    /// output is saved to `output_file`.
    CommandRun {
        stdout: String,
        stderr: String,
        exit_code: i32,
        output_file: Option<PathBuf>,
    },
    /// Termination: task completed with a summary.
    TaskSolved(String),
    /// Termination: needs more information.
    InsufficientData(String),
    /// Termination: unrecoverable failure.
    TaskFailed(String),
    /// A message was sent to another session.
    SendMessage(String),
    /// The action was NOT executed — the [`ToolExecutor`] classified it as
    /// `DestructiveSuspicious` and returned this instead The implementation session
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
            Self::ReadFile(_) | Self::WriteFile(_) | Self::ListDirectory(_) => true,
            Self::TaskSolved(_)
            | Self::InsufficientData(_)
            | Self::TaskFailed(_)
            | Self::SendMessage(_) => true,
            Self::CommandRun { exit_code, .. } => *exit_code == 0,
            Self::ConfirmationRequired { .. } => false,
        }
    }

    /// Human-readable summary of the result for logging and recording.
    pub fn summary(&self) -> String {
        match self {
            Self::ReadFile(content) => content.clone(),
            Self::WriteFile(bytes) => format!("wrote {bytes} bytes"),
            Self::ListDirectory(entries) => {
                format!("listed {} entries", entries.len())
            }
            Self::CommandRun { stdout, stderr, .. } => {
                if stderr.is_empty() {
                    stdout.clone()
                } else {
                    format!("{stdout}\n{stderr}")
                }
            }
            Self::TaskSolved(summary) => summary.clone(),
            Self::InsufficientData(question) => format!("needs more information: {question}"),
            Self::TaskFailed(reason) => format!("task failed: {reason}"),
            Self::SendMessage(target) => format!("message sent to: {target}"),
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
    fn readfile_is_safe() {
        let action = Action::ReadFile {
            path: "src/main.rs".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn listdirectory_is_safe() {
        let action = Action::ListDirectory { path: "src".into() };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn tasksolved_is_safe() {
        let action = Action::TaskSolved {
            summary: "done".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn insufficientdata_is_safe() {
        let action = Action::InsufficientData {
            question: "which file?".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn taskfailed_is_safe() {
        let action = Action::TaskFailed {
            reason: "permission denied".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn sendmessage_is_safe() {
        let action = Action::SendMessage {
            target: "main".into(),
            text: "need help".into(),
        };
        assert_eq!(action.tier(), ActionTier::Safe);
    }

    #[test]
    fn writefile_is_destructive_local() {
        let action = Action::WriteFile {
            path: "src/main.rs".into(),
            content: "fn main() {}".into(),
        };
        assert_eq!(action.tier(), ActionTier::DestructiveLocal);
    }

    #[test]
    fn runcommand_is_destructive_suspicious() {
        let action = Action::RunCommand {
            command: "rm -rf /".into(),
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
            Action::ReadFile {
                path: "f.txt".into(),
            },
            Action::WriteFile {
                path: "o.txt".into(),
                content: "data".into(),
            },
            Action::ListDirectory { path: "dir".into() },
            Action::RunCommand {
                command: "echo ok".into(),
            },
            Action::TaskSolved {
                summary: "completed".into(),
            },
            Action::InsufficientData {
                question: "which path?".into(),
            },
            Action::TaskFailed {
                reason: "no permission".into(),
            },
            Action::SendMessage {
                target: "main".into(),
                text: "need clarification".into(),
            },
        ];
        for action in actions {
            let json = serde_json::to_string(&action).unwrap();
            let back: Action = serde_json::from_str(&json).unwrap();
            assert_eq!(action, back);
        }
    }
}
