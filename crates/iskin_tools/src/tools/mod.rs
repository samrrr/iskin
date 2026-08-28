//! Tool definitions -- one module per tool, each exporting a `definition() -> Tool`.
//!
//! Tool handlers and their LLM-facing definitions live together:
//! the handler knows how to execute, the definition says what the LLM sees.

pub mod advance_from_0_to_next_stage;
pub mod advance_from_1_to_next_stage;
pub mod advance_from_2_to_next_stage;
pub mod advance_from_3_to_next_stage;
pub mod advance_from_4_to_next_stage;
pub mod advance_from_5_to_next_stage;
pub mod completion;
pub mod delete;
pub mod edit;
pub mod implementation_complete;
pub mod need_info;
mod paths;
pub mod provide_fix_info;
pub mod provide_item_info;
pub mod read;
pub mod request_fix;
pub mod run_command;
pub mod strategy_generation_complete;
pub mod verification_complete;
pub mod write;

use iskin_types::tool::ToolRegistry;

/// Basic tools available to every session.
#[must_use]
pub fn base_toolset() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.register(read::definition());
    reg.register(write::definition());
    reg.register(edit::definition());
    reg.register(delete::definition());
    reg.register(run_command::definition());
    reg
}

/// Tools for the Stage 0 conversation/dialogue session.
#[must_use]
pub fn conversation_toolset() -> ToolRegistry {
    let mut reg = base_toolset();
    reg.register(advance_from_0_to_next_stage::definition());
    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_has_advance() {
        let reg = conversation_toolset();
        let names: Vec<&str> = reg.tool_names();
        assert_eq!(names.len(), 6);
        assert!(names.contains(&"advance_from_0_to_next_stage"));
    }

    #[test]
    fn base_toolset_has_real_handlers() {
        let reg = base_toolset();
        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
        for tool in reg.iter() {
            let result = rt.block_on(tool.handler.execute(serde_json::json!({})));
            let err_msg = result.expect_err("handler should error with missing args");
            assert_ne!(
                err_msg,
                "tool handler not set (deserialized or cloned Tool has no handler)"
            );
        }
    }

    #[test]
    fn terminal_tools_signal_should_stop() {
        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");

        let terminal = [
            implementation_complete::definition(Box::new(|| Ok(()))),
            strategy_generation_complete::definition(Box::new(|| Ok(()))),
        ];
        for tool in terminal {
            let out = rt
                .block_on(tool.handler.execute(serde_json::json!({})))
                .expect("terminal tool should succeed without args");
            assert!(
                out.should_stop,
                "{} must be terminal (should_stop = true)",
                tool.name
            );
        }
    }

    /// A non-terminal tool must not end its session: only the stage's
    /// completion tool sets `should_stop`. Checked on a real tool doing real
    /// work, since the flag comes from execution, not from the definition.
    #[test]
    fn normal_tools_do_not_signal_should_stop() {
        // The file tools are confined to the configured roots, and other tests
        // in this binary may have already claimed them -- put the fixture
        // wherever this process is actually allowed to read.
        let fallback = tempfile::TempDir::with_prefix("tools_should_stop").expect("tempdir");
        let root = iskin_config::try_workspace_path()
            .or_else(iskin_config::try_storage_path)
            .cloned()
            .unwrap_or_else(|| fallback.path().to_path_buf());
        let file = root.join("should_stop_fixture.md");
        std::fs::write(&file, "content").expect("write fixture");

        let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
        let out = rt
            .block_on(
                read::definition()
                    .handler
                    .execute(serde_json::json!({"path": file.display().to_string()})),
            )
            .expect("read should succeed");
        assert_eq!(out.message, "content");
        assert!(!out.should_stop, "read must not be terminal");

        let _ = std::fs::remove_file(&file);
    }
}
