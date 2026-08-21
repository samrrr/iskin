//! create_plan tool -- creates a goal plan.

use iskin_types::tool::{ArgumentKind, Tool, ToolArgument};

use super::noop::NoopHandler;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "create_plan".into(),
        description: "Create a goal plan.".into(),
        arguments: vec![ToolArgument {
            name: "goal".into(),
            kind: ArgumentKind::String,
            required: true,
            description: "Goal description for the plan.".into(),
        }],
        handler: Box::new(NoopHandler),
    }
}
