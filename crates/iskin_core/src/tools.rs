//! Session tool sets. Each session kind gets its own tool set.
//! Stages decide which tools to give their sessions — the registry
//! is generic and knows nothing about session or stage types.

use iskin_types::tool::{ArgumentKind, Tool, ToolArgument, ToolRegistry};

pub fn conversation_toolset() -> ToolRegistry {
    let mut reg = base_toolset();
    reg.register(Tool {
        name: "report_to_user".into(),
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
    });
    reg.register(Tool {
        name: "advance_from_0_to_next_stage".into(),
        description: "Transition from Stage 0 dialogue to Stage 1 strategy generation. \
                     Call this when the user indicates they are satisfied with the plan. \
                     The current plan.md will be saved and execution will proceed to the next stage.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Brief summary of the plan being advanced".to_string(),
        }],
    });
    reg
}

pub fn impl_toolset() -> ToolRegistry {
    let mut reg = base_toolset();
    reg.register(Tool {
        name: "report_to_user".into(),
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
    });
    reg.register(Tool {
        name: "implementation_complete".into(),
        description: "Signal that the implementation is complete.".into(),
        arguments: vec![ToolArgument {
            name: "summary".into(),
            kind: ArgumentKind::String,
            required: false,
            description: "Summary of what was done".to_string(),
        }],
    });
    reg
}

pub fn main_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Tool {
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
    });
    reg.register(Tool {
        name: "create_plan".into(),
        description: "Create a goal plan.".into(),
        arguments: vec![ToolArgument {
            name: "goal".into(),
            kind: ArgumentKind::String,
            required: true,
            description: "Goal description for the plan.".into(),
        }],
    });
    reg.register(Tool {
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
    });
    reg.register(Tool {
        name: "sleep".into(),
        description: "Pause execution for a number of seconds.".into(),
        arguments: vec![ToolArgument {
            name: "seconds".into(),
            kind: ArgumentKind::Integer,
            required: true,
            description: "Number of seconds to sleep.".into(),
        }],
    });
    reg
}

/// Basic tools available to EVERY session per docs/specs/tools/tools.md §3.2.
pub fn base_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(Tool {
        name: "read".into(),
        description: "Read a file from the filesystem.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to read.".into(),
            },
            ToolArgument {
                name: "offset".into(),
                kind: ArgumentKind::Integer,
                required: false,
                description: "Line offset to start reading from.".into(),
            },
            ToolArgument {
                name: "limit".into(),
                kind: ArgumentKind::Integer,
                required: false,
                description: "Maximum number of lines to read.".into(),
            },
        ],
    });
    reg.register(Tool {
        name: "write".into(),
        description: "Write content to a file.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to write.".into(),
            },
            ToolArgument {
                name: "content".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Content to write to the file.".into(),
            },
            ToolArgument {
                name: "overwrite".into(),
                kind: ArgumentKind::Boolean,
                required: false,
                description: "Whether to overwrite an existing file. Defaults to false.".into(),
            },
        ],
    });
    reg.register(Tool {
        name: "edit".into(),
        description: "Edit a file by replacing exact text.".into(),
        arguments: vec![
            ToolArgument {
                name: "path".into(),
                kind: ArgumentKind::Path,
                required: true,
                description: "Path to the file to edit.".into(),
            },
            ToolArgument {
                name: "edits".into(),
                kind: ArgumentKind::Json,
                required: true,
                description:
                    "Array of edit operations, each with 'old_text' and 'new_text' fields.".into(),
            },
        ],
    });
    reg.register(Tool {
        name: "delete".into(),
        description: "Delete a file.".into(),
        arguments: vec![ToolArgument {
            name: "path".into(),
            kind: ArgumentKind::Path,
            required: true,
            description: "Path to the file to delete.".into(),
        }],
    });
    reg.register(Tool {
        name: "run_command".into(),
        description: "Execute a shell command.".into(),
        arguments: vec![
            ToolArgument {
                name: "command".into(),
                kind: ArgumentKind::String,
                required: true,
                description: "Shell command to execute.".into(),
            },
            ToolArgument {
                name: "cwd".into(),
                kind: ArgumentKind::Path,
                required: false,
                description: "Working directory for the command.".into(),
            },
        ],
    });
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_has_report_and_advance() {
        let reg = conversation_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 7);
        assert!(names.contains(&"report_to_user"));
        assert!(names.contains(&"advance_from_0_to_next_stage"));
    }

    #[test]
    fn main_has_four_tools() {
        let reg = main_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 4);
        assert!(names.contains(&"send_message"));
        assert!(names.contains(&"create_plan"));
        assert!(names.contains(&"spawn_impl"));
        assert!(names.contains(&"sleep"));
    }

    #[test]
    fn impl_has_seven_tools() {
        let reg = impl_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 7);
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"delete"));
        assert!(names.contains(&"run_command"));
        assert!(names.contains(&"report_to_user"));
        assert!(names.contains(&"implementation_complete"));
    }
}
