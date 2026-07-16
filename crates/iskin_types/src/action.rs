//! Actions, their results, and typed state transitions (L4).

use serde::{Deserialize, Serialize};

/// An action the agent can take. Executed by `iskin_tools`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Action {
    ReadFile { path: String },
    WriteFile { path: String, content: String },
    RunCommand { command: String },
    // TODO: network fetch, LLM sub-call, ask user, etc.
}

/// Result of executing an `Action`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub ok: bool,
    /// Raw output (file content, command stdout/stderr, error text).
    pub output: String,
}

/// LLM output as a typed state transition: chosen action + expected new state.
/// The expected state enables verification by monitors (expected vs. actual).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub action: Action,
    /// What the world should look like after the action succeeds.
    pub expected_state: String,
}
