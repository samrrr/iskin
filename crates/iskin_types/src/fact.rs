//! Facts and entities — the atoms of IskIn memory.

use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// Unique identifier of a fact in the world model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FactId(pub u64);

/// Unique identifier of an entity in the world model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntityId(pub u64);

/// An entity the world model knows about: user, file, server, task, program.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entity {
    pub id: EntityId,
    /// Canonical name, e.g. "user:nikita", "file:/etc/hosts".
    pub name: String,
    /// Entity kind, e.g. "person", "file", "host", "program".
    pub kind: String,
}

/// Where a fact came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FactSource {
    /// The user stated it.
    UserSaid,
    /// The LLM inferred it.
    LlmInferred,
    /// A tool returned it.
    ToolReturned,
    /// Observed from the environment by `iskin_env`.
    EnvObserved,
}

/// Epistemic kind: what sort of knowledge this is. Drives decay speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FactKind {
    /// Stable world fact ("Nikita lives in Saint Petersburg"). Slow decay.
    World,
    /// Personal experience ("last build failed on missing import"). Fast decay.
    Experience,
    /// Procedural rule ("verify a path exists before reading"). Reinforced by use.
    ProceduralRule,
    /// Belief/opinion, updated with evidence.
    Belief,
    /// Raw observation, not yet consolidated.
    Observation,
    /// Instruction from the user.
    Instruction,
}

/// A single structured fact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fact {
    pub id: FactId,
    pub kind: FactKind,
    pub source: FactSource,
    /// Entities this fact is about.
    pub entities: Vec<EntityId>,
    /// Human/LLM-readable statement of the fact.
    pub statement: String,
    /// 0.0–1.0 — how sure are we.
    pub confidence: f32,
    /// Temporal binding: from when the fact holds. `None` = unknown/always.
    pub valid_from: Option<Timestamp>,
    /// Temporal binding: until when the fact holds. `None` = still true.
    pub valid_until: Option<Timestamp>,
    /// When the fact was recorded.
    pub recorded_at: Timestamp,
}
