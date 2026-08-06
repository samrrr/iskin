//! Pinned context -- uncompressable context for implementation sessions (M2.5).
//!
//! The selector pre-fills an implementation session's context at creation time with
//! the files, instructions, and facts it needs. This context is marked
//! uncompressable: it survives context-window compaction and is re-injected
//! on every pipeline step, so the implementation session can never forget it.

use serde::{Deserialize, Serialize};

/// Context that is pinned at the TOP of an implementation session's context window.
/// Survives compaction. Cannot be forgotten.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedContext {
    /// File paths to read and pin (relative to workspace root).
    pub files: Vec<String>,
    /// Additional instructions that never leave context.
    pub instructions: String,
    /// Relevant facts that must not be evicted.
    pub facts: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_context_serde_roundtrip() {
        let context = PinnedContext {
            files: vec!["src/main.rs".into(), "Cargo.toml".into()],
            instructions: "This is a Rust project".into(),
            facts: vec!["project uses edition 2021".into()],
        };
        let json = serde_json::to_string(&context).unwrap();
        let back: PinnedContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back.files, context.files);
        assert_eq!(back.instructions, context.instructions);
        assert_eq!(back.facts, context.facts);
    }

    #[test]
    fn pinned_context_empty_serde() {
        let context = PinnedContext {
            files: Vec::new(),
            instructions: String::new(),
            facts: Vec::new(),
        };
        let json = serde_json::to_string(&context).unwrap();
        let back: PinnedContext = serde_json::from_str(&json).unwrap();
        assert!(back.files.is_empty());
        assert!(back.instructions.is_empty());
        assert!(back.facts.is_empty());
    }
}
