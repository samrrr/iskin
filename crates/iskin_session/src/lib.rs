//! iskin_session — session persistence and transcript management.
//!
//! Owns the Session model, Transcript, persistence logic, and the
//! SessionRegistry. Depends on iskin_types for shared domain types
//! (SessionState, FactId, etc.).

pub mod session;
pub mod transcript;

pub use session::{
    compact_session, compact_session_with_text, compute_compaction_layout, default_compaction_text,
    persist_session_to_disk, session_needs_compaction, CompactionLayout, FactItem, Message,
    MessageVariant, PinnedData, PinnedDataKind, RunState, Session, SessionConfig, SessionId,
    SessionKind, SessionRegistry,
};
pub use transcript::Transcript;
