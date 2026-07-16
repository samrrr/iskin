//! iskin_tools — action executor (mutations).
//!
//! Registry and execution of actions: read/write files, run commands,
//! network. Receives an Action, returns a result. All world-mutating
//! code and its safety policy (what needs confirmation) live here.

// TODO: implement iskin_types::traits::ToolExecutor.
