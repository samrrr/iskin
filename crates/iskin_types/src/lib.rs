//! iskin_types — shared vocabulary of the system.
//!
//! Types and traits used by more than one crate live here. Zero IO, zero logic.
//! Rule: no re-exports of these items from other crates — one canonical import
//! path per type (`iskin_types::Fact`, never `iskin_memory::Fact`).

pub use plan::{LeafOutcome, LeafResult};

pub mod action;
pub mod config;
pub mod env;
pub mod fact;
pub mod goal;
pub mod pinned;
pub mod plan;
pub mod relation;
pub mod selection;
pub mod session;
pub mod stream;
pub mod tool;
pub mod traits;
pub mod transcript;

pub use action::{Action, ActionResult, ActionTier, Transition};
pub use env::{FileEntry, FileMetadata};
pub use fact::{Entity, EntityId, Fact, FactId, FactKind, FactSource};
pub use goal::{Goal, GoalId};
pub use pinned::PinnedContext;
pub use relation::Relation;
pub use selection::{FactScores, RankedFacts, ScoredFact};
pub use stream::{
    Assessment, AssessmentAxis, AssessmentLevel, AssessmentResult, DecomposedIntent,
    InboundUserMessage, OutboundAgentMessage, SessionState, StepResult, StreamEvent,
    StreamEventStatus, StreamId, StreamKind, StreamMessage,
};
pub use traits::{IskinError, Stream};
pub use session::{
    FactItem, Message, MessageVariant, PinnedData, PinnedDataKind, Session, SessionId,
    SessionKind, SessionRegistry,
};
pub use transcript::Transcript;

/// Unix timestamp, seconds. Facts keep this compact integer form; richer
/// `chrono` timestamps are reserved for the stream model (`stream.rs`).
pub type Timestamp = i64;
