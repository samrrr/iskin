//! Session registry integration -- loads sessions from disk, wires them
//! into the orchestrator, and archives completed sessions.
//!
//! Re-exports `SessionRegistry` from `iskin_types` and provides
//! orchestration-specific helpers.

use std::io;
use std::path::Path;
use std::sync::Arc;

use iskin_prompts::SystemPrompts;
use iskin_session::MessageVariant;
use iskin_session::{persist_session_to_disk, Session, SessionId, SessionKind};
use iskin_types::SessionState;

/// Re-export the registry for convenience.
pub use iskin_session::SessionRegistry;

/// Persist a session to its on-disk location using registry-held data.
///
/// Returns `Ok(())` on success. Silently returns `Ok(())` if the session
/// is not in the registry (race between completion and archive).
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
/// Uses `prompts.impl_template` as the system prompt for the impl session.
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
        SessionKind::new(SessionKind::IMPLEMENTATION),
        SessionState::Passive,
    );
    session.system_prompt = prompts.impl_template.clone();
    let _ = session.push_and_persist(MessageVariant::System {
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

    #[tokio::test]
    async fn create_impl_session_persists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        iskin_config::try_set_storage_path(tmp.path().to_path_buf());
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
        assert!(session_dir.join("transcript-000.json").exists());

        // Check in memory.
        let s = ptr.read().await;
        assert_eq!(s.id, SessionId("impl_test_1".into()));
        assert_eq!(s.kind, SessionKind::new(SessionKind::IMPLEMENTATION));
        assert_eq!(s.system_prompt, "impl system prompt");
        assert_eq!(s.messages.len(), 1);
    }
}
