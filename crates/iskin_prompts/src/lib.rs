//! iskin_prompts -- centralised LLM prompt templates.
//!
//! Every prompt sent to an LLM lives as a `.md` file in `src/prompts/`
//! and is embedded into the binary via `include_str!()`.
//! This crate is pure text: it knows nothing about facts, goals, actions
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

pub static INGRESS_FACT_EXTRACTION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/ingress-fact-extraction.md")));
pub static CORE_ACTION_SELECTION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/core-action-selection.md")));
pub static PLANNER_PLAN_GENERATION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/planner-plan-generation.md")));
pub static INTENT_DECOMPOSITION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/intent-decomposition.md")));
pub static DECOMPOSER_ASSESSMENT: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/decomposer-assessment.md")));
pub static DECOMPOSER_CLARIFY: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/decomposer-clarify.md")));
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
pub static RECORDER_CLASSIFICATION: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/recorder-classification.md")));

// ===== Render functions =====

pub fn render_ingress_prompt(message: &str) -> String {
    INGRESS_FACT_EXTRACTION.replace("{message}", message)
}

pub fn render_core_prompt(goal: &str, context: &str, actions: &str) -> String {
    CORE_ACTION_SELECTION
        .replace("{goal}", goal)
        .replace("{context}", context)
        .replace("{actions}", actions)
}

pub fn render_planner_prompt(intent: &str) -> String {
    PLANNER_PLAN_GENERATION.replace("{intent}", intent)
}

pub fn render_intent_decomposition_prompt(conversation: &str) -> String {
    INTENT_DECOMPOSITION.replace("{message}", conversation)
}

pub fn render_assessment_prompt(history: &str, current_message: &str) -> String {
    format!(
        "Conversation history:\n{history}\n\n\
         CURRENT MESSAGE: {current_message}\n\n\
         Assess this message. Output ONLY valid JSON."
    )
}

pub fn render_clarify_prompt(original_message: &str, unclear_summary: &str) -> String {
    format!(
        "User said: {original_message}\n\n\
         What is unclear: {unclear_summary}\n\n\
         Ask ONE question:"
    )
}

pub fn render_recorder_prompt(action_desc: &str, result_desc: &str) -> String {
    RECORDER_CLASSIFICATION
        .replace("{action_description}", action_desc)
        .replace("{result_description}", result_desc)
}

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

    const ALL_PLACEHOLDER_KEYS: &[&str] = &[
        "{message}",
        "{goal}",
        "{context}",
        "{actions}",
        "{intent}",
        "{action_description}",
        "{result_description}",
    ];

    #[test]
    fn test_render_ingress_prompt() {
        let prompt = render_ingress_prompt("I live in Saint Petersburg");
        assert!(prompt.contains("I live in Saint Petersburg"));
        assert!(prompt.contains("JSON array"));
        assert!(prompt.contains("\"World\""));
        assert!(prompt.contains("\"UserSaid\""));
    }

    #[test]
    fn test_render_core_prompt() {
        let prompt = render_core_prompt(
            "Fix the build error",
            "- build.rs line 42 fails",
            "read, write, edit, report_to_main",
        );
        assert!(prompt.contains("Fix the build error"));
        assert!(prompt.contains("- build.rs line 42 fails"));
        assert!(prompt.contains("expected_state"));
        assert!(prompt.contains("report_to_main"));
    }

    #[test]
    fn test_render_planner_prompt() {
        let prompt = render_planner_prompt("create a hello world crate");
        assert!(prompt.contains("User intent: create a hello world crate"));
        assert!(prompt.contains("\"goal\""));
        assert!(prompt.contains("\"steps\""));
        assert!(prompt.contains("never exceed 10"));
        assert!(prompt.contains("execution order"));
    }

    #[test]
    fn test_render_intent_decomposition_prompt() {
        let prompt = render_intent_decomposition_prompt("fix it");
        assert!(prompt.contains("Conversation:\nfix it"));
        assert!(prompt.contains("\"status\": \"ready\""));
        assert!(prompt.contains("\"status\": \"clarify\""));
        assert!(prompt.contains("intent decomposition front-end"));
    }

    #[test]
    fn test_render_recorder_prompt() {
        let prompt = render_recorder_prompt("read /etc/hosts", "file contained 3 host entries");
        assert!(prompt.contains("Action: read /etc/hosts"));
        assert!(prompt.contains("Result: file contained 3 host entries"));
        assert!(prompt.contains("worth_remembering"));
    }

    #[test]
    fn test_all_placeholders_replaced() {
        let rendered_prompts = [
            render_ingress_prompt("some message"),
            render_core_prompt("some goal", "some context", "some actions"),
            render_planner_prompt("some intent"),
            render_intent_decomposition_prompt("some conversation"),
            render_recorder_prompt("some action", "some result"),
        ];
        for prompt in &rendered_prompts {
            for placeholder_key in ALL_PLACEHOLDER_KEYS {
                assert!(
                    !prompt.contains(placeholder_key),
                    "stray placeholder {placeholder_key} left in rendered prompt:\n{prompt}"
                );
            }
        }
    }

    #[test]
    fn test_mandatory_placeholders_present() {
        // Every prompt must contain these -- enforced at build time.
        // If a prompt is missing one, this test fails and CI blocks the PR.
        let prompts: &[(&str, &str)] = &[
            ("INGRESS_FACT_EXTRACTION", INGRESS_FACT_EXTRACTION.as_str()),
            ("CORE_ACTION_SELECTION", CORE_ACTION_SELECTION.as_str()),
            ("PLANNER_PLAN_GENERATION", PLANNER_PLAN_GENERATION.as_str()),
            ("INTENT_DECOMPOSITION", INTENT_DECOMPOSITION.as_str()),
            ("DECOMPOSER_ASSESSMENT", DECOMPOSER_ASSESSMENT.as_str()),
            ("DECOMPOSER_CLARIFY", DECOMPOSER_CLARIFY.as_str()),
            ("STAGE_0_DIALOGUE_PROMPT", STAGE_0_DIALOGUE_PROMPT.as_str()),
            ("RECORDER_CLASSIFICATION", RECORDER_CLASSIFICATION.as_str()),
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

    #[test]
    fn test_decomposer_assessment_is_not_empty() {
        assert!(!DECOMPOSER_ASSESSMENT.is_empty());
        assert!(DECOMPOSER_ASSESSMENT.contains("clarity"));
        assert!(DECOMPOSER_ASSESSMENT.contains("actionability"));
        assert!(DECOMPOSER_ASSESSMENT.contains("JSON"));
    }

    #[test]
    fn test_render_assessment_prompt() {
        let prompt = render_assessment_prompt("history line 1\nhistory line 2", "fix the bug");
        assert!(prompt.contains("Conversation history:"));
        assert!(prompt.contains("history line 1"));
        assert!(prompt.contains("history line 2"));
        assert!(prompt.contains("CURRENT MESSAGE: fix the bug"));
        assert!(prompt.contains("Output ONLY valid JSON"));
    }

    #[test]
    fn test_decomposer_clarify_is_not_empty() {
        assert!(!DECOMPOSER_CLARIFY.is_empty());
        assert!(DECOMPOSER_CLARIFY.contains("ONE specific question"));
    }

    #[test]
    fn test_render_clarify_prompt() {
        let prompt = render_clarify_prompt("fix it", "clarity: missing what to fix");
        assert!(prompt.contains("User said: fix it"));
        assert!(prompt.contains("What is unclear: clarity: missing what to fix"));
        assert!(prompt.contains("Ask ONE question:"));
    }

    #[test]
    fn test_static_templates_are_not_empty() {
        let static_templates: &[(&str, &str)] = &[
            ("DECOMPOSER_ASSESSMENT", DECOMPOSER_ASSESSMENT.as_str()),
            ("DECOMPOSER_CLARIFY", DECOMPOSER_CLARIFY.as_str()),
        ];
        for (name, template) in static_templates {
            assert!(
                !template.is_empty(),
                "static template {name} must not be empty"
            );
            assert!(
                !template.trim().is_empty(),
                "static template {name} must contain non-whitespace content"
            );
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
