//! verification_complete tool — signals that a verification session has
//! finished writing its verdict file.

use async_trait::async_trait;
use iskin_types::tool::{Tool, ToolHandler, ToolOutput};

/// Validation callback run before completion is signalled: `Ok(())` lets the
/// session finish; `Err(message)` is reported back to the LLM as a tool error
/// so it can fix the verdict file and retry.
pub type ValidationFn = Box<dyn Fn() -> Result<(), String> + Send + Sync>;

#[must_use]
pub fn definition(validate: ValidationFn) -> Tool {
    Tool {
        name: "verification_complete".into(),
        description: "Call this when you have finished verifying this plan item and \
                     writing the verdict JSON to disk. Signals that this verification \
                     session is complete."
            .into(),
        arguments: vec![],
        handler: Box::new(VerificationCompleteHandler { validate }),
    }
}

struct VerificationCompleteHandler {
    validate: ValidationFn,
}

#[async_trait]
impl ToolHandler for VerificationCompleteHandler {
    async fn execute(&self, _args: serde_json::Value) -> Result<ToolOutput, String> {
        (self.validate)()?;
        Ok(ToolOutput::terminal("verification complete"))
    }
}
