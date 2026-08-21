//! sleep tool -- pauses execution for a number of seconds.

use iskin_types::tool::{ArgumentKind, Tool, ToolArgument};

use super::noop::NoopHandler;

#[must_use]
pub fn definition() -> Tool {
    Tool {
        name: "sleep".into(),
        description: "Pause execution for a number of seconds.".into(),
        arguments: vec![ToolArgument {
            name: "seconds".into(),
            kind: ArgumentKind::Integer,
            required: true,
            description: "Number of seconds to sleep.".into(),
        }],
        handler: Box::new(NoopHandler),
    }
}
