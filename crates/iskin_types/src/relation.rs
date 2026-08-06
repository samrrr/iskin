//! Relations between entities -- the edges of the world-model graph.

use serde::{Deserialize, Serialize};

use crate::fact::EntityId;

/// A directed relation between two entities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    /// The subject / source side.
    pub from: EntityId,
    /// Relation kind, e.g. "belongs_to", "contains", "depends_on", "runs_on".
    pub kind: String,
    /// The object / target side.
    pub to: EntityId,
}

/// Well-known relation kinds. Free-form strings are allowed; these are canonical.
pub mod kind {
    /// Entity is part of / contained by another: file → project, crate → workspace.
    pub const BELONGS_TO: &str = "belongs_to";
    /// Entity contains / owns another: project → file, directory → file.
    pub const CONTAINS: &str = "contains";
    /// Entity depends on another: crate → dependency, task → prerequisite.
    pub const DEPENDS_ON: &str = "depends_on";
    /// Entity runs / executes on another: process → host, program → OS.
    pub const RUNS_ON: &str = "runs_on";
    /// Entity is owned by another: file → user, server → person.
    pub const OWNED_BY: &str = "owned_by";
    /// Entity is the same as another (identity merge / alias).
    pub const SAME_AS: &str = "same_as";
}
