//! iskin_types — shared vocabulary of the system.
//!
//! Types and traits used by more than one crate live here. Zero IO, zero logic.
//! Rule: no re-exports of these items from other crates — one canonical import
//! path per type (`iskin_types::Fact`, never `iskin_memory::Fact`).

pub mod action;
pub mod config;
pub mod env;
pub mod fact;
pub mod goal;
pub mod relation;
pub mod stream;
pub mod traits;

pub use action::{Action, ActionResult, Transition};
pub use env::{FileEntry, FileMetadata};
pub use fact::{Entity, EntityId, Fact, FactId, FactKind, FactSource};
pub use goal::{Goal, GoalId};
pub use relation::Relation;
pub use traits::IskinError;

/// Unix timestamp, seconds. Kept as a plain integer to avoid a chrono
/// dependency at the vocabulary level.
pub type Timestamp = i64;
