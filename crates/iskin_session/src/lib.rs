//! iskin_session — session persistence and transcript management.
//!
//! Owns the Session model, Transcript, persistence logic, and the
//! SessionRegistry. Depends on iskin_types for shared domain types
//! (SessionState, FactId, etc.).

pub mod session;
pub mod transcript;

pub use session::{
    compact_session, persist_session_to_disk, session_needs_compaction, FactItem, Message,
    MessageVariant, PinnedData, PinnedDataKind, Session, SessionId, SessionKind, SessionRegistry,
};
pub use transcript::Transcript;
