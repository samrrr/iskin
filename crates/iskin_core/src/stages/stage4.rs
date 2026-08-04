use crate::stage_machine::{Stage, StageResult};

#[derive(Default)]
pub struct Stage4;
impl Stage for Stage4 {
    fn tick(&mut self) -> StageResult {
        StageResult::Running
    }
}
