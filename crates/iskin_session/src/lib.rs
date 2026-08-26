//! iskin_session -- session persistence and transcript management.
//!
//! Owns the Session model, Transcript, persistence logic, and the
//! SessionRegistry. Depends on iskin_types for shared domain types
//! (SessionState, etc.).

#![allow(unused_crate_dependencies)]

pub mod session;
pub mod transcript;

pub use session::{
    compact_session, compact_session_with_text, compute_compaction_layout, default_compaction_text,
    persist_session_to_disk, run_one_step, session_needs_compaction, CompactionLayout, Message,
    MessageVariant, PinnedData, PinnedDataKind, RunState, Session, SessionConfig, SessionId,
    SessionKind, SessionMode, SessionRegistry, StepOutcome,
};
pub use transcript::Transcript;

use std::sync::{Arc, LazyLock};

/// Global session registry -- all active sessions live here.
/// Initialised on first access. Thread-safe via `SessionRegistry`'s internal mutex.
pub static SESSIONS: LazyLock<Arc<SessionRegistry>> =
    LazyLock::new(|| Arc::new(SessionRegistry::new()));
