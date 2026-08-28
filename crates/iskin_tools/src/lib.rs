//! iskin_tools -- the LLM-facing tool catalog.
//!
//! One file per tool under `tools/`: its definition (name, description,
//! arguments) and its handler (execute) live together, so adding a tool means
//! adding one module and registering it in a toolset (`iskin_core::tools`).
//!
//! All world-mutating code lives in those handlers.

pub mod tools;
