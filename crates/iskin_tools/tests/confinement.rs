//! End-to-end confinement: the file tools must accept the paths the pipeline
//! actually uses (workspace code, storage plans) and refuse anything else.
//!
//! Sets the process-wide roots once, so it lives in its own test binary.

// The tool handlers are reached through `Tool::handler`, whose `execute` comes
// from the trait; these crates are linked for that and for the async runtime.
use async_trait as _;
use iskin_env as _;
use iskin_logger as _;

fn tool(name: &str) -> iskin_types::tool::Tool {
    match name {
        "read" => iskin_tools::tools::read::definition(),
        "write" => iskin_tools::tools::write::definition(),
        "edit" => iskin_tools::tools::edit::definition(),
        "delete" => iskin_tools::tools::delete::definition(),
        other => panic!("unknown tool {other}"),
    }
}

#[tokio::test]
async fn file_tools_are_confined_to_workspace_and_storage() {
    let workspace = tempfile::TempDir::with_prefix("conf_ws").expect("tempdir");
    let storage = tempfile::TempDir::with_prefix("conf_st").expect("tempdir");
    assert!(iskin_config::try_set_workspace_path(
        workspace.path().to_path_buf()
    ));
    assert!(iskin_config::try_set_storage_path(
        storage.path().to_path_buf()
    ));

    // Storage: what every stage does -- write a plan, read it back, edit it.
    let plan = storage
        .path()
        .join("state/plan/stage_0/plan.md")
        .display()
        .to_string();
    tool("write")
        .handler
        .execute(serde_json::json!({"path": &plan, "content": "# Plan\n"}))
        .await
        .expect("writing a plan into storage must work");
    let out = tool("read")
        .handler
        .execute(serde_json::json!({"path": &plan}))
        .await
        .expect("reading it back must work");
    assert!(out.message.contains("# Plan"));
    tool("edit")
        .handler
        .execute(serde_json::json!({
            "path": &plan,
            "edits": [{"old_text": "# Plan", "new_text": "# Refined"}]
        }))
        .await
        .expect("editing a plan must work");

    // Workspace: a relative path, as code changes arrive.
    tool("write")
        .handler
        .execute(serde_json::json!({"path": "src/main.rs", "content": "fn main() {}"}))
        .await
        .expect("writing project code must work");
    assert!(workspace.path().join("src/main.rs").exists());

    // Outside both roots: every tool must refuse.
    let outside = "/tmp/iskin-confinement-escape.txt";
    for name in ["write", "read", "edit", "delete"] {
        let args = match name {
            "write" => serde_json::json!({"path": outside, "content": "x"}),
            "edit" => serde_json::json!({
                "path": outside, "edits": [{"old_text": "a", "new_text": "b"}]
            }),
            _ => serde_json::json!({"path": outside}),
        };
        let err = tool(name)
            .handler
            .execute(args)
            .await
            .expect_err("tool must refuse a path outside the roots");
        assert!(
            err.contains("outside the allowed roots"),
            "{name}: unexpected error: {err}"
        );
    }
    assert!(
        !std::path::Path::new(outside).exists(),
        "the refused write must not have created the file"
    );

    // Traversal out of the workspace.
    let err = tool("write")
        .handler
        .execute(serde_json::json!({"path": "../escaped.txt", "content": "x"}))
        .await
        .expect_err("traversal must be refused");
    assert!(err.contains("outside the allowed roots"), "err: {err}");

    // Cleanup inside storage still works.
    tool("delete")
        .handler
        .execute(serde_json::json!({"path": &plan}))
        .await
        .expect("deleting inside storage must work");
}
