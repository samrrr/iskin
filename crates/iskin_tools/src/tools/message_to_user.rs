//! message_to_user tool — sends a message to the user.

use async_trait::async_trait;
use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolHandler};

pub fn definition() -> Tool {
    Tool {
        name: "message_to_user".into(),
        description: "Send a message to the user. Set wait=true when you need an answer, \
                     wait=false when you are just informing and will continue working."
            .into(),
        arguments: vec![
            ToolArgument {
                name: "message".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The message to send to the user.".into(),
            },
            ToolArgument {
                name: "wait".into(),
                kind: ArgumentKind::Boolean,
                required: true,
                description: "true: wait for user reply. false: continue working.".into(),
            },
        ],
        handler: Box::new(ReportToUserHandler),
    }
}

struct ReportToUserHandler;

#[async_trait]
impl ToolHandler for ReportToUserHandler {
    async fn execute(&self, args: serde_json::Value) -> Result<String, String> {
        let message = args["message"].as_str().unwrap_or("");
        Ok(message.to_string())
    }
}
