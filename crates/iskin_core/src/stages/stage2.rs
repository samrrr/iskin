use crate::stage_machine::{Stage, StageResult};

#[derive(Default)]
pub struct Stage2;
impl Stage for Stage2 {
    async fn tick(&mut self) -> StageResult {
        StageResult::Running
    }
}
