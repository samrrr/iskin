use crate::stage_machine::{Stage, StageResult};
use iskin_session::{Session, SessionId, SessionKind, SessionRegistry};
use iskin_types::stream::StreamEvent;
use iskin_types::SessionState;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

pub struct Stage0 {
    prompt: String,
    registry: Arc<RwLock<SessionRegistry>>,
    event_tx: Option<broadcast::Sender<StreamEvent>>,
    session_id: Option<SessionId>,
    spawned: bool,
}

impl Stage0 {
    pub fn new(
        prompt: String,
        registry: Arc<RwLock<SessionRegistry>>,
        event_tx: Option<broadcast::Sender<StreamEvent>>,
    ) -> Self {
        Self {
            prompt,
            registry,
            event_tx,
            session_id: None,
            spawned: false,
        }
    }
}

impl Stage for Stage0 {
    fn tick(&mut self) -> StageResult {
        if self.spawned {
            return StageResult::Running;
        }
        // Create the dialogue session
        let id = SessionId("dialogue".to_string());
        let mut session =
            Session::new(id.clone(), SessionKind::Conversation, SessionState::Passive);
        session.system_prompt = self.prompt.clone();

        let mut registry = self.registry.blocking_write();
        registry.insert(session);
        drop(registry);

        // Announce to Web UI
        if let Some(ref tx) = self.event_tx {
            let _ = tx.send(StreamEvent::StreamCreated {
                stream_id: id.0.clone(),
                label: "Dialogue".to_string(),
                stream_type: "dialogue".to_string(),
                state: SessionState::Passive,
            });
        }

        self.session_id = Some(id);
        self.spawned = true;
        StageResult::Running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage0_creates_one_dialogue_session() {
        let registry = Arc::new(RwLock::new(SessionRegistry::new()));
        let mut stage = Stage0::new("test prompt".into(), registry.clone(), None);

        // Before tick: no session
        assert_eq!(registry.blocking_read().len(), 0);

        // Tick: creates session
        stage.tick();
        assert_eq!(registry.blocking_read().len(), 1);

        // Second tick: no-op
        stage.tick();
        assert_eq!(registry.blocking_read().len(), 1);
    }
}
