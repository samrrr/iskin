use crate::stage_machine::{Stage, StageResult};

#[derive(Default)]
pub struct Stage5;
impl Stage for Stage5 {
    async fn tick(&mut self) -> StageResult {
        StageResult::Running
    }
}
