//! Stage machine -- drives the pipeline from analysis to completion.
//!
//! ```text
//! Stage0 (dialogue) → Stage1 (strategy) → Stage2 (plan) → Stage3 (verify)
//! → Stage4 (impl) → Stage5 (review) → Done
//! ```

use crate::stages::{Stage0, Stage1, Stage2, Stage3, Stage4, Stage5};

/// The current stage of the pipeline.
pub enum StageMachine {
    Stage0(Stage0),
    Stage1(Stage1),
    Stage2(Stage2),
    Stage3(Stage3),
    Stage4(Stage4),
    Stage5(Stage5),
    Done,
}

/// Result of one tick of a stage.
#[derive(Debug, PartialEq)]
pub enum StageResult {
    /// Stage is running -- check again next tick.
    Running,
    /// Advance to the specified stage number.
    Advance(u8),
}

/// A stage in the pipeline.
#[allow(async_fn_in_trait)]
pub trait Stage {
    /// Advance one tick. Called by the orchestrator loop.
    async fn tick(&mut self) -> StageResult;
}
