//! spawn_impl tool -- spawns an implementation sub-agent.

use iskin_types::tool::{ArgumentKind, Tool, ToolArgument};

use super::noop::NoopHandler;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "spawn_impl".into(),
        description: "Spawn an implementation sub-agent.".into(),
        arguments: vec![
            ToolArgument {
                name: "goal".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Goal description for the sub-agent.".into(),
            },
            ToolArgument {
                name: "files".into(),
                kind: ArgumentKind::Json,
                required: false,
                description: "Optional list of file paths the sub-agent should work with.".into(),
            },
        ],
        handler: Box::new(NoopHandler),
    }
}
