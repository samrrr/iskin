use crate::stage_machine::{Stage, StageResult};

#[derive(Default)]
pub struct Stage3;
impl Stage for Stage3 {
    async fn tick(&mut self) -> StageResult {
        StageResult::Running
    }
}
