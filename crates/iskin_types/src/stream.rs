//! Reasoning streams and monitor decisions (L5–L6).

use serde::{Deserialize, Serialize};

use crate::goal::GoalId;

/// Unique identifier of a reasoning stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StreamId(pub u64);

/// Current state of a reasoning stream, as seen by its monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamState {
    pub id: StreamId,
    pub goal: GoalId,
    /// Short description of where the stream currently is.
    pub summary: String,
    /// Number of actions taken so far.
    pub steps: u32,
}

/// Monitor verdict about a stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MonitorDecision {
    /// Stream produced a useful result — integrate into main state.
    Merge,
    /// Stream is progressing — let it run.
    Continue,
    /// Stream is stuck, looping, or diverged — terminate. Reason is logged.
    Kill { reason: String },
}
