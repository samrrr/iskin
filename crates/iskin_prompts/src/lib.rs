//! iskin_prompts -- centralised LLM prompt templates.
//!
//! Every prompt sent to an LLM lives as a `.md` file in `src/prompts/`
//! and is embedded into the binary via `include_str!()`.
//! This crate is pure text: it knows nothing about goals, actions
//! as types, or LLM transports (W4). Callers format their typed data into
//! strings and pass them in.
//!
//! Substitution uses `String::replace` instead of `format!` so the same
//! `{key}` templates can later be loaded from disk (`prompts_dir` in the
//! config, decision D5) without changing any rendering code.

use std::io;
use std::path::Path;
use std::sync::LazyLock;

/// Normalize platform line endings: `\r\n` → `\n`.
/// `include_str!` preserves the file's raw bytes -- on Windows (git autocrlf)
/// this means `\r\n`. Normalizing once at first access makes behaviour
/// deterministic regardless of build platform.
fn normalize_lf(raw: &str) -> String {
    raw.replace("\r\n", "\n")
}

// ===== Prompts (embedded from src/prompts/) =====

pub static CORE_ACTION_SELECTION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/core-action-selection.md")));
pub static PLANNER_PLAN_GENERATION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/planner-plan-generation.md")));
pub static INTENT_DECOMPOSITION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/intent-decomposition.md")));
pub static STAGE_0_DIALOGUE_PROMPT: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-0-dialogue.md")));
pub static STAGE_1_STRATEGY: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-strategy.md")));
pub static STAGE_1_DEDUP: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-dedup.md")));
pub static STAGE_1_REVIEW: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-review.md")));
pub static STAGE_1_FIX: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-fix.md")));
pub static STAGE_1_RANK: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-rank.md")));
pub static STAGE_1_DIALOGUE: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-1-dialogue.md")));
// ===== SystemPrompts =====

/// Holds the system prompts for the orchestrator sessions:
/// Conversation, Main, Implementation, and Stage 0 Dialogue.
#[derive(Debug, Clone)]
pub struct SystemPrompts {
    pub conversation: String,
    pub main: String,
    pub impl_template: String,
    pub dialogue: String,
}

impl SystemPrompts {
    /// Create SystemPrompts with explicit values (useful for tests).
    pub fn new(conversation: &str, main: &str, impl_template: &str) -> Self {
        Self {
            conversation: conversation.to_string(),
            main: main.to_string(),
            impl_template: impl_template.to_string(),
            dialogue: STAGE_0_DIALOGUE_PROMPT.to_string(),
        }
    }

    /// Load prompts from `.md` files in `prompts_dir`.
    pub fn load(prompts_dir: &Path) -> io::Result<Self> {
        let conversation =
            Self::read_or_default(&prompts_dir.join("conversation.md"), &INTENT_DECOMPOSITION);
        let main = Self::read_or_default(&prompts_dir.join("main.md"), &PLANNER_PLAN_GENERATION);
        let impl_template =
            Self::read_or_default(&prompts_dir.join("impl.md"), &CORE_ACTION_SELECTION);
        let dialogue = Self::read_or_default(
            &prompts_dir.join("stage-0-dialogue.md"),
            &STAGE_0_DIALOGUE_PROMPT,
        );
        Ok(Self {
            conversation,
            main,
            impl_template,
            dialogue,
        })
    }

    fn read_or_default(path: &Path, default: &str) -> String {
        match std::fs::read_to_string(path) {
            Ok(content) if !content.trim().is_empty() => content,
            _ => default.to_string(),
        }
    }

    /// Get default prompts using the built-in template constants.
    pub fn defaults() -> Self {
        Self {
            conversation: INTENT_DECOMPOSITION.to_string(),
            main: PLANNER_PLAN_GENERATION.to_string(),
            impl_template: CORE_ACTION_SELECTION.to_string(),
            dialogue: STAGE_0_DIALOGUE_PROMPT.to_string(),
        }
    }
}

// ===== Tests =====

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mandatory_placeholders_present() {
        // Every prompt must contain these -- enforced at build time.
        // If a prompt is missing one, this test fails and CI blocks the PR.
        let prompts: &[(&str, &str)] = &[
            ("CORE_ACTION_SELECTION", CORE_ACTION_SELECTION.as_str()),
            ("PLANNER_PLAN_GENERATION", PLANNER_PLAN_GENERATION.as_str()),
            ("INTENT_DECOMPOSITION", INTENT_DECOMPOSITION.as_str()),
            ("STAGE_0_DIALOGUE_PROMPT", STAGE_0_DIALOGUE_PROMPT.as_str()),
        ];

        const MANDATORY: &[&str] = &["{workspace_dir}", "{storage_dir}"];

        for (name, prompt) in prompts {
            assert!(!prompt.is_empty(), "prompt {name} is empty");
            for placeholder in MANDATORY {
                let count = prompt.matches(placeholder).count();
                assert!(
                    count == 1,
                    "prompt {name}: {placeholder} must appear exactly once, found {count} times. \
                     Each placeholder (path, storage dir, etc.) must be defined in exactly ONE \
                     place in the prompt. Never duplicate paths -- it creates divergence risk \
                     when one occurrence gets updated and the other doesn't."
                );
            }
        }
    }

    // ── SystemPrompts tests ──

    #[test]
    fn system_prompts_new_roundtrip() {
        let prompts = SystemPrompts::new("conv", "main", "impl");
        assert_eq!(prompts.conversation, "conv");
        assert_eq!(prompts.main, "main");
        assert_eq!(prompts.impl_template, "impl");
    }

    #[test]
    fn system_prompts_defaults_use_builtin_templates() {
        let prompts = SystemPrompts::defaults();
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION.as_str());
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION.as_str());
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION.as_str());
    }

    #[test]
    fn system_prompts_load_from_temp_dir_with_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("conversation.md"), "conv prompt\n").unwrap();
        std::fs::write(dir.path().join("main.md"), "main prompt\n").unwrap();
        std::fs::write(dir.path().join("impl.md"), "impl prompt\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert!(prompts.conversation.contains("conv prompt"));
        assert!(prompts.main.contains("main prompt"));
        assert!(prompts.impl_template.contains("impl prompt"));
    }

    #[test]
    fn system_prompts_load_from_empty_dir_uses_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION.as_str());
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION.as_str());
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION.as_str());
    }

    #[test]
    fn system_prompts_load_partial_dir_mixed() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("conversation.md"), "custom conv\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert!(prompts.conversation.contains("custom conv"));
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION.as_str());
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION.as_str());
    }

    #[test]
    fn system_prompts_load_nonexistent_dir_uses_defaults() {
        let prompts = SystemPrompts::load(Path::new("/nonexistent/prompts/dir"))
            .expect("load from nonexistent dir");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION.as_str());
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION.as_str());
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION.as_str());
    }

    #[test]
    fn system_prompts_load_empty_files_use_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("conversation.md"), "   \n").unwrap();
        std::fs::write(dir.path().join("main.md"), "").unwrap();
        std::fs::write(dir.path().join("impl.md"), "\n\n").unwrap();

        let prompts = SystemPrompts::load(dir.path()).expect("load");
        assert_eq!(prompts.conversation, INTENT_DECOMPOSITION.as_str());
        assert_eq!(prompts.main, PLANNER_PLAN_GENERATION.as_str());
        assert_eq!(prompts.impl_template, CORE_ACTION_SELECTION.as_str());
    }
}
