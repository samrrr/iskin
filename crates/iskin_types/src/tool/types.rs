//! Tool definitions, registry, and 5-stage validation pipeline.
//!
//! Every tool call passes through five stages:
//! 1. TOOL EXISTS — is the tool name in the registry?
//! 2. ARGS KNOWN — no hallucinated/unknown argument names?
//! 3. REQUIRED PRESENT — all mandatory args provided?
//! 4. TYPES MATCH — each arg value matches declared ArgumentKind?
//! 5. PRECONDITIONS — tool-specific checks (handled by executor, not registry).
//!
//! See `docs/design/tools.md` for the full specification.

use serde::{Deserialize, Serialize};

// ── Tool definition ──────────────────────────────────────────────────

/// A named function with typed arguments that the LLM can call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub arguments: Vec<ToolArgument>,
}

/// One argument a [`Tool`] accepts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolArgument {
    pub name: String,
    pub kind: ArgumentKind,
    pub required: bool,
    pub description: String,
}

/// The type of value expected for a [`ToolArgument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgumentKind {
    /// Any JSON string.
    String,
    /// A JSON number that is an integer (no fractional part).
    Integer,
    /// Any JSON number.
    Float,
    /// A JSON boolean.
    Boolean,
    /// A filesystem path — JSON string with additional preconditions.
    Path,
    /// Any JSON value — always passes type check.
    Json,
}

impl ArgumentKind {
    /// Human-readable name used in error messages.
    pub fn type_name(&self) -> &'static str {
        match self {
            ArgumentKind::String => "a string",
            ArgumentKind::Integer => "an integer",
            ArgumentKind::Float => "a number",
            ArgumentKind::Boolean => "a boolean",
            ArgumentKind::Path => "a string (path)",
            ArgumentKind::Json => "any JSON value",
        }
    }

    /// Check whether `value` matches this kind's JSON type.
    pub fn matches(&self, value: &serde_json::Value) -> bool {
        match self {
            ArgumentKind::String | ArgumentKind::Path => value.is_string(),
            ArgumentKind::Integer => value.is_number() && is_integer(value),
            ArgumentKind::Float => value.is_number(),
            ArgumentKind::Boolean => value.is_boolean(),
            // Json accepts anything — if the arg exists at all, it passes.
            ArgumentKind::Json => true,
        }
    }
}

/// True when a JSON number has no fractional part (i.e. it's an integer).
///
/// Checks exact integer representations first (`as_i64`/`as_u64`) to
/// avoid f64 precision loss for large integers (>2^53). Falls back to
/// `fract() == 0.0` only when the value is stored as a float in the
/// JSON document.
pub(crate) fn is_integer(value: &serde_json::Value) -> bool {
    if value.as_i64().is_some() || value.as_u64().is_some() {
        true
    } else if let Some(n) = value.as_f64() {
        n.fract() == 0.0
    } else {
        false
    }
}

// ── Session kind & availability matrix ────────────────────────────────

/// Session kind determines which tools a session is permitted to use.
///
/// See `tools.md` §3.2 for the full availability matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// Leaf session — can only report back to main.
    Conversation,
    /// Orchestrator session — can send messages, create plans, spawn impls, sleep.
    Main,
    /// Worker session — filesystem access + reporting.
    Impl,
}
