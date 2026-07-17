//! Actions, their results, and typed state transitions (L4).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::env::FileEntry;

/// An action the agent can take. Executed by `iskin_tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    ReadFile { path: String },
    WriteFile { path: String, content: String },
    ListDirectory { path: String },
    RunCommand { command: String },
    NoOp,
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
    /// The action completed with no side effects.
    NoOp,
}

impl ActionResult {
    /// Whether the action completed successfully.
    pub fn is_success(&self) -> bool {
        match self {
            Self::ReadFile(_) | Self::WriteFile(_) | Self::ListDirectory(_) | Self::NoOp => true,
            Self::CommandRun { exit_code, .. } => *exit_code == 0,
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
            Self::NoOp => String::new(),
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
