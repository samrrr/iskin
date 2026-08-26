//! implementation_complete tool — signals an item's implementation is done.
//!
//! Terminal tool for Stage 4 impl sessions. A validation closure checks that
//! the impl session wrote its result file before completion is signalled.

use iskin_types::tool::Tool;

use super::completion;
use super::strategy_generation_complete::ValidationFn;

/// Build the impl-session terminal tool. `validate` runs before completion is
/// signalled: `Ok(())` lets the session finish; `Err(message)` is reported
/// back to the LLM so it can write the result file and retry.
#[must_use]
pub fn definition(validate: ValidationFn) -> Tool {
    completion::definition(
        "implementation_complete",
        "Signal that this item's implementation is finished. Write your result \
         (JSON with `status` and `summary`) to the result file first, then call this.",
        validate,
    )
}
