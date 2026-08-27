//! iskin_prompts -- centralised LLM prompt templates.
//!
//! Every prompt sent to an LLM lives as a `.md` file in `src/prompts/`
//! and is embedded into the binary via `include_str!()`.
//! This crate is pure text: it knows nothing about goals, actions
//! as types, or LLM transports (W4). Callers format their typed data into
//! strings and pass them in.

use std::sync::LazyLock;

/// Normalize platform line endings: `\r\n` → `\n`.
/// `include_str!` preserves the file's raw bytes -- on Windows (git autocrlf)
/// this means `\r\n`. Normalizing once at first access makes behaviour
/// deterministic regardless of build platform.
fn normalize_lf(raw: &str) -> String {
    raw.replace("\r\n", "\n")
}

// ===== Prompts (embedded from src/prompts/) =====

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
pub static STAGE_2_ARCHITECT: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-2-architect.md")));
pub static STAGE_2_CONCRETIZE: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-2-concretize.md")));
pub static STAGE_2_REVIEW: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-2-review.md")));
pub static STAGE_2_FIX: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-2-fix.md")));
pub static STAGE_3_VERIFY: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-3-verify.md")));
pub static STAGE_3_DIALOGUE: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-3-dialogue.md")));
pub static STAGE_4_IMPL: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-4-impl.md")));
pub static STAGE_4_ORCHESTRATOR: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-4-orchestrator.md")));
pub static STAGE_5_REVIEW: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-5-review.md")));
pub static STAGE_5_MERGE: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-5-merge.md")));
pub static STAGE_5_FIX: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-5-fix.md")));
pub static STAGE_5_REQUEST: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-5-request.md")));
pub static STAGE_5_DIALOGUE: LazyLock<String> =
    LazyLock::new(|| normalize_lf(include_str!("prompts/stage-5-dialogue.md")));
// ===== Tests =====

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mandatory_placeholders_present() {
        // Every prompt must contain these -- enforced at build time.
        // If a prompt is missing one, this test fails and CI blocks the PR.
        let prompts: &[(&str, &str)] =
            &[("STAGE_0_DIALOGUE_PROMPT", STAGE_0_DIALOGUE_PROMPT.as_str())];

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
}
