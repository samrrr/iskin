//! Goals and their decomposition.

use serde::{Deserialize, Serialize};

/// Unique identifier of a goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GoalId(pub u64);

/// A goal or sub-goal the agent is pursuing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Goal {
    pub id: GoalId,
    /// What should become true, stated declaratively.
    pub statement: String,
    /// Parent goal if this is a sub-goal produced by decomposition.
    pub parent: Option<GoalId>,
}
