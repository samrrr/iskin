//! iskin_core -- the assembler.
//!
//! Stage machine, session orchestration, and planning pipeline.
//! Wires everything through iskin_types traits.
//! All knowledge of the whole system lives here and only here.

pub mod orchestrator;
pub mod session_registry;
pub mod stage_machine;
pub mod stages;
pub mod tools;

#[cfg(test)]
pub(crate) mod test_support;
