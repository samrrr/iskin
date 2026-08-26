// Integration test: unwrap/expect is idiomatic here (a failing test should panic).
#![allow(clippy::unwrap_used, clippy::expect_used, unused_crate_dependencies)]

//! Integration test: Session persistence via push_and_persist.
//!
//! Verifies that push_and_persist writes to messages immediately
//! and the session survives a reload from disk.

use iskin_session::{
    MessageVariant, Session, SessionId, SessionKind, SessionMode, SessionRegistry,
};
use iskin_types::SessionState;

#[test]
fn push_and_persist_writes_message_immediately() {
    let temp_dir = tempfile::TempDir::new().expect("tempdir");
    iskin_config::try_set_storage_path(temp_dir.path().to_path_buf());

    let mut session = Session::new(
        SessionId("immediate-test".into()),
        SessionKind::new(SessionKind::CONVERSATION),
        SessionState::Running,
        SessionMode::Dialogue,
    );
    session.system_prompt = "You are an AI.".to_string();

    // Push a user message via push_and_persist.
    session
        .push_and_persist(MessageVariant::User {
            text: "Привет".to_string(),
        })
        .expect("push_and_persist must succeed");

    // 1. Message must be in session.messages IMMEDIATELY.
    assert_eq!(
        session.messages.len(),
        1,
        "message must appear in messages immediately"
    );
    let body = session.messages[0].variant.body();
    assert_eq!(body, "Привет", "message body must match");

    // 2. Message must survive reload from disk.
    let registry =
        SessionRegistry::load_from_disk(temp_dir.path()).expect("load_from_disk must succeed");
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let messages = rt.block_on(async {
        let ptr = registry
            .get(&SessionId("immediate-test".into()))
            .expect("session must exist on disk");
        let s = ptr.read().await;
        s.messages.clone()
    });
    assert_eq!(messages.len(), 1, "reloaded session must have the message");
    assert_eq!(messages[0].variant.body(), "Привет");
}
