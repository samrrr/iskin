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
