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
    reg.register(t::completion::definition(
        "cleanup_merge_complete",
        "Call this when you have written the merged master report to disk.",
        validate,
    ));
    reg
}

/// Tools for a Stage 5 fix session.
#[must_use]
pub fn cleanup_fix_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::edit::definition());
    reg.register(t::write::definition());
    reg.register(t::completion::definition(
        "cleanup_fix_complete",
        "Call this when you have applied the fix for your assigned finding.",
        Box::new(|| Ok(())),
    ));
    reg
}

/// Tools for the Stage 5 cleanup-review dialogue session.
#[must_use]
pub fn stage5_dialogue_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(t::read::definition());
    reg.register(t::write::definition());
    reg.register(t::edit::definition());
    reg.register(t::delete::definition());
    reg.register(t::run_command::definition());
    reg.register(t::advance_from_5_to_next_stage::definition());
    reg
}
