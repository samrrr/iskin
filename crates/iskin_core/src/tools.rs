//! Session tool sets. Each session kind gets its own tool set.
//!
//! Re-exports from `iskin_tools::tools` — tool definitions live alongside
//! their handlers in the tools crate. This module exists so that
//! `iskin_core` callers don't need to know about the `iskin_tools` crate
//! layout (W4: all wiring happens in iskin_core).

pub use iskin_tools::tools::{
    conversation_toolset, impl_toolset, main_toolset,
};
