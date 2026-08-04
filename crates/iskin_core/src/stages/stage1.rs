use crate::stage_machine::{Stage, StageResult};

#[derive(Default)]
pub struct Stage1;
impl Stage for Stage1 {
    async fn tick(&mut self) -> StageResult {
        StageResult::Running
    }
}
