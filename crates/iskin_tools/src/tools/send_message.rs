//! send_message tool -- sends a message to another session.

use iskin_types::tool::{ArgumentKind, Tool, ToolArgument};

use super::noop::NoopHandler;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "send_message".into(),
        description: "Send a message to another session.".into(),
        arguments: vec![
            ToolArgument {
                name: "target".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Target session identifier.".into(),
            },
            ToolArgument {
                name: "text".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "The message body.".into(),
            },
        ],
        handler: Box::new(NoopHandler),
    }
}
