//! Session registry integration — loads sessions from disk, wires them
//! into the orchestrator, and archives completed sessions.
//!
//! Re-exports `SessionRegistry` from `iskin_types` and provides
//! orchestration-specific helpers.

use std::io;
use std::path::Path;
use std::sync::Arc;

use iskin_prompts::SystemPrompts;
use iskin_types::session::{persist_session_to_disk, Session, SessionId, SessionKind};
use iskin_types::SessionState;

/// Re-export the registry for convenience.
pub use iskin_types::session::SessionRegistry;

/// Ensure the orchestrator's permanent sessions (Conversation and Main)
/// exist in the registry, creating them if they don't.
///
/// After loading from disk, this guarantees the registry always has
/// `"conversation"` and `"main"` session entries.
pub fn ensure_orchestrator_sessions(registry: &mut SessionRegistry, prompts: &SystemPrompts) {
    if registry.get(&SessionId("conversation".into())).is_none() {
        let mut session = Session::new(
            SessionId("conversation".into()),
            SessionKind::Conversation,
            SessionState::Passive,
        );
        session.system_prompt = prompts.conversation.clone();
        registry.insert(session);
    }

    if registry.get(&SessionId("main".into())).is_none() {
        let mut session = Session::new(
            SessionId("main".into()),
            SessionKind::Main,
            SessionState::Passive,
        );
        session.system_prompt = prompts.main.clone();
        registry.insert(session);
    }
}

/// Persist a session to its on-disk location using registry-held data.
///
/// Returns `Ok(())` on success. Silently returns `Ok(())` if the session
/// is not in the registry (race between completion and archive).
///
/// TODO(M3.6): This is the intended bridge from in-memory registry to
/// disk. Currently `persist_transcript` handles persistence directly and
/// then updates the registry separately — this function could replace
/// the disk-write step in `persist_transcript` for a cleaner single
/// code-path.
pub async fn persist_registry_session(
    registry: &SessionRegistry,
    session_id: &SessionId,
    data_dir: &Path,
) -> io::Result<()> {
    let Some(ptr) = registry.get(session_id) else {
        return Ok(());
    };
    let session = ptr.read().await;
    persist_session_to_disk(&session, data_dir)
}

/// Convenience: create an implementation session, insert into registry,
/// and persist to disk.
///
/// TODO(M3.6): Wire this into the orchestrator's implementation job
/// creation so the registry tracks impl sessions from birth (not just
/// after first persist). Currently impl sessions enter the registry
/// lazily via `persist_transcript`, which means they are absent from
/// the registry until the first write to disk completes.
pub async fn create_impl_session(
    registry: &mut SessionRegistry,
    session_id: &str,
    goal: &str,
    prompts: &SystemPrompts,
    data_dir: &Path,
) -> io::Result<Arc<tokio::sync::RwLock<Session>>> {
    let id = SessionId(session_id.to_string());
    let mut session = Session::new(
        id.clone(),
        SessionKind::Implementation,
        SessionState::Passive,
    );
    session.system_prompt = prompts.impl_template.clone();
    session.push(iskin_types::MessageVariant::System {
        text: format!("GOAL: {goal}"),
    });
    let ptr = registry.insert(session);
    {
        let s = ptr.read().await;
        persist_session_to_disk(&s, data_dir)?;
    }
    Ok(ptr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_prompts() -> SystemPrompts {
        SystemPrompts::new(
            "conv system prompt",
            "main system prompt",
            "impl system prompt",
        )
    }

    #[test]
    fn ensure_creates_missing_sessions() {
        let mut registry = SessionRegistry::new();
        assert!(registry.is_empty());

        let prompts = test_prompts();
        ensure_orchestrator_sessions(&mut registry, &prompts);
        assert_eq!(registry.len(), 2);

        let conv = registry
            .get(&SessionId("conversation".into()))
            .expect("conversation should exist");
        let conv = conv.blocking_read();
        assert_eq!(conv.kind, SessionKind::Conversation);
        assert_eq!(conv.state, SessionState::Passive);
        assert_eq!(conv.system_prompt, "conv system prompt");

        let main = registry
            .get(&SessionId("main".into()))
            .expect("main should exist");
        let main = main.blocking_read();
        assert_eq!(main.kind, SessionKind::Main);
        assert_eq!(main.state, SessionState::Passive);
        assert_eq!(main.system_prompt, "main system prompt");
    }

    #[test]
    fn ensure_does_not_overwrite_existing() {
        let mut registry = SessionRegistry::new();
        let mut session = Session::new(
            SessionId("conversation".into()),
            SessionKind::Conversation,
            SessionState::Active,
        );
        session.system_prompt = "custom prompt".to_string();
        session.push(iskin_types::MessageVariant::User {
            text: "existing message".into(),
        });
        registry.insert(session);

        let prompts = test_prompts();
        ensure_orchestrator_sessions(&mut registry, &prompts);
        assert_eq!(registry.len(), 2);

        let conv = registry
            .get(&SessionId("conversation".into()))
            .expect("conversation still exists");
        let conv = conv.blocking_read();
        assert_eq!(conv.state, SessionState::Active);
        assert_eq!(conv.system_prompt, "custom prompt");
        assert_eq!(conv.messages.len(), 1);
    }

    #[tokio::test]
    async fn create_impl_session_persists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();

        let mut registry = SessionRegistry::new();
        let prompts = test_prompts();
        let ptr = create_impl_session(
            &mut registry,
            "impl_test_1",
            "Write tests",
            &prompts,
            data_dir,
        )
        .await
        .expect("create impl session");

        assert_eq!(registry.len(), 1);

        // Check on disk.
        let session_dir = data_dir.join("sessions").join("impl_test_1");
        assert!(session_dir.join("index.json").exists());
        assert!(session_dir.join("transcript-000.jsonl").exists());

        // Check in memory.
        let s = ptr.read().await;
        assert_eq!(s.id, SessionId("impl_test_1".into()));
        assert_eq!(s.kind, SessionKind::Implementation);
        assert_eq!(s.system_prompt, "impl system prompt");
        assert_eq!(s.messages.len(), 1);
    }
}
