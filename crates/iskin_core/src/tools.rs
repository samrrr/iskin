//! Session tool sets. Each session kind gets its own tool set.
//!
//! Re-exports from `iskin_tools::tools` -- tool definitions live alongside
//! their handlers in the tools crate. This module exists so that
//! `iskin_core` callers don't need to know about the `iskin_tools` crate
//! layout (W4: all wiring happens in iskin_core).

pub use iskin_tools::tools::conversation_toolset;

use iskin_tools::tools as t;
use iskin_types::tool::ToolRegistry;

/// Tools for the Stage 1 strategy selection dialogue session.
#[must_use]
pub fn stage1_dialogue_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::advance_from_1_to_next_stage::definition());
    reg
}

/// Tools for a Stage 1 strategy generation session.
#[must_use]
pub fn strategy_generation_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::run_command::definition());
    reg.register(t::strategy_generation_complete::definition(validate));
    reg
}

// ── Stage 2 ─────────────────────────────────────────────────────────

/// Tools for a Stage 2 Expand (architect) session.
#[must_use]
pub fn stage2_expand_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::completion::definition(
        "expand_complete",
        "Call this when you have finished expanding the plan: plan.md (index table) \
         and every item file are written to disk.",
        validate,
    ));
    reg
}

/// Tools for a Stage 2 Concretize session.
#[must_use]
pub fn stage2_concretize_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::completion::definition(
        "concretize_complete",
        "Call this when you have filled the testing/review/fix steps with concrete specifics.",
        validate,
    ));
    reg
}

/// Tools for a Stage 2 Review session (writes the review sidecar only).
#[must_use]
pub fn stage2_review_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::run_command::definition());
    reg.register(t::completion::definition(
        "review_complete",
        "Call this after you have written your verdict to plan.review.json. \
         Do not modify any plan files — only the review sidecar.",
        validate,
    ));
    reg
}

/// Tools for a Stage 2 Fix session.
#[must_use]
pub fn stage2_fix_toolset(validate: t::strategy_generation_complete::ValidationFn) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::completion::definition(
        "fix_complete",
        "Call this when you have fixed the plan to address every review issue.",
        validate,
    ));
    reg
}

/// Tools for the Stage 2 user-review dialogue session.
#[must_use]
pub fn stage2_dialogue_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::advance_from_2_to_next_stage::definition());
    reg
}

// ── Stage 3 ─────────────────────────────────────────────────────────

/// Tools for a Stage 3 plan-verification session.
#[must_use]
pub fn verification_toolset(validate: t::verification_complete::ValidationFn) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::run_command::definition());
    reg.register(t::verification_complete::definition(validate));
    reg
}

/// Tools for the Stage 3 verification-review dialogue session.
#[must_use]
pub fn stage3_dialogue_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::advance_from_3_to_next_stage::definition());
    reg
}

// ── Stage 4 ─────────────────────────────────────────────────────────

/// Tools for a Stage 4 impl session (implements one plan item).
#[must_use]
pub fn impl_toolset(validate: t::strategy_generation_complete::ValidationFn) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::implementation_complete::definition(validate));
    reg
}

/// Tools for the Stage 4 execution-orchestrator dialogue session.
#[must_use]
pub fn stage4_orchestrator_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::provide_item_info::definition());
    reg.register(t::advance_from_4_to_next_stage::definition());
    reg
}

// ── Stage 5 ─────────────────────────────────────────────────────────

/// Tools for a Stage 5 cleanliness-review session.
#[must_use]
pub fn cleanup_review_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::run_command::definition());
    reg.register(t::write::definition());
    reg.register(t::completion::definition(
        "cleanup_review_complete",
        "Call this when you have finished scanning and written your findings \
         report to disk.",
        validate,
    ));
    reg
}

/// Tools for the Stage 5 merge session.
#[must_use]
pub fn cleanup_merge_toolset(
    validate: t::strategy_generation_complete::ValidationFn,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::run_command::definition());
    reg.register(t::completion::definition(
        "cleanup_merge_complete",
        "Call this when you have written the merged master report to disk.",
        validate,
    ));
    reg
}

/// Tools for a Stage 5 fix session that is allowed to change code.
///
/// Used for trivial and minor findings, for user-requested fixes, and for any
/// session restarted with the user's answer.
#[must_use]
pub fn cleanup_fix_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::edit::definition());
    reg.register(t::write::definition());
    reg.register(t::run_command::definition());
    reg.register(t::need_info::definition());
    reg.register(t::completion::definition(
        "cleanup_fix_complete",
        "Call this when you have applied the fix for your assigned finding.",
        Box::new(|| Ok(())),
    ));
    reg
}

/// Tools for a Stage 5 fix session that must ask before changing code.
///
/// Same as [`cleanup_fix_toolset`] minus `edit` and `write`: a medium-severity
/// finding should not be "fixed" on a guess. The session either escalates with
/// `need_info` or completes having found nothing to change; once the user
/// answers, it is re-spawned with the full toolset.
///
/// `run_command` is still here: reading code in this project means running
/// scripts (grep, cargo, ripgrep), and there is no other way to explore the
/// filesystem. That does mean a shell can write, so "ask first" is a prompt
/// instruction here, not a structural guarantee — withholding `edit`/`write`
/// keeps the intent obvious without crippling exploration.
#[must_use]
pub fn cleanup_escalate_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::run_command::definition());
    reg.register(t::need_info::definition());
    reg.register(t::completion::definition(
        "cleanup_fix_complete",
        "Call this only if, after reading the code, there is nothing to change. \
         If a change IS needed, use need_info — do not edit files here.",
        Box::new(|| Ok(())),
    ));
    reg
}

/// Tools for the Stage 5 cleanup dialogue session.
///
/// This session talks to the user, relays fix-session questions
/// (`provide_fix_info`) and delegates any code change the user asks for to a
/// fresh impl session (`request_fix`) rather than editing files itself. It has
/// `run_command` because answering "what was found and why" means exploring
/// the code, and that requires a shell.
#[must_use]
pub fn stage5_dialogue_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::run_command::definition());
    reg.register(t::provide_fix_info::definition());
    reg.register(t::request_fix::definition());
    reg.register(t::advance_from_5_to_next_stage::definition());
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every session needs a shell: `run_command` is the only way to discover
    /// the filesystem (there is no list/glob/grep tool), so a session without
    /// it can only read paths it already knows and has to guess the rest.
    /// Reading code in this project means running scripts.
    #[test]
    fn every_toolset_has_a_shell() {
        let ok = |_: ()| Ok(());
        let sets: Vec<(&str, ToolRegistry)> = vec![
            ("conversation", conversation_toolset()),
            ("stage1_dialogue", stage1_dialogue_toolset()),
            (
                "strategy_generation",
                strategy_generation_toolset(Box::new(move || ok(()))),
            ),
            ("stage2_expand", stage2_expand_toolset(Box::new(|| Ok(())))),
            (
                "stage2_concretize",
                stage2_concretize_toolset(Box::new(|| Ok(()))),
            ),
            ("stage2_review", stage2_review_toolset(Box::new(|| Ok(())))),
            ("stage2_fix", stage2_fix_toolset(Box::new(|| Ok(())))),
            ("stage2_dialogue", stage2_dialogue_toolset()),
            ("verification", verification_toolset(Box::new(|| Ok(())))),
            ("stage3_dialogue", stage3_dialogue_toolset()),
            ("impl", impl_toolset(Box::new(|| Ok(())))),
            ("stage4_orchestrator", stage4_orchestrator_toolset()),
            (
                "cleanup_review",
                cleanup_review_toolset(Box::new(|| Ok(()))),
            ),
            ("cleanup_merge", cleanup_merge_toolset(Box::new(|| Ok(())))),
            ("cleanup_fix", cleanup_fix_toolset()),
            ("cleanup_escalate", cleanup_escalate_toolset()),
            ("stage5_dialogue", stage5_dialogue_toolset()),
        ];
        for (name, reg) in sets {
            let names = reg.tool_names();
            assert!(
                names.contains(&"run_command"),
                "{name} must have run_command: {names:?}"
            );
        }
    }

    /// The dialogue session delegates code changes instead of making them: no
    /// `edit`/`write`/`delete`. A shell can still write, so this keeps the
    /// intent obvious rather than enforcing it absolutely.
    #[test]
    fn stage5_dialogue_has_no_edit_tools() {
        let reg = stage5_dialogue_toolset();
        let names = reg.tool_names();
        for forbidden in ["write", "edit", "delete"] {
            assert!(
                !names.contains(&forbidden),
                "dialogue must not have '{forbidden}': {names:?}"
            );
        }
        for required in [
            "read",
            "run_command",
            "provide_fix_info",
            "request_fix",
            "advance_from_5_to_next_stage",
        ] {
            assert!(
                names.contains(&required),
                "dialogue needs '{required}': {names:?}"
            );
        }
    }

    #[test]
    fn fix_toolset_can_edit_and_escalate() {
        let reg = cleanup_fix_toolset();
        let names = reg.tool_names();
        for required in ["read", "edit", "write", "need_info", "cleanup_fix_complete"] {
            assert!(
                names.contains(&required),
                "fix needs '{required}': {names:?}"
            );
        }
    }

    /// A medium finding gets no edit tools on the first attempt: it must ask.
    /// `run_command` stays — exploration needs it.
    #[test]
    fn escalate_toolset_has_no_edit_tools() {
        let reg = cleanup_escalate_toolset();
        let names = reg.tool_names();
        for forbidden in ["write", "edit", "delete"] {
            assert!(
                !names.contains(&forbidden),
                "escalating fix must not have '{forbidden}': {names:?}"
            );
        }
        assert!(names.contains(&"need_info"), "names: {names:?}");
        assert!(names.contains(&"read"), "names: {names:?}");
        assert!(names.contains(&"run_command"), "names: {names:?}");
    }
}
