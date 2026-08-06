//! iskin_tools -- action executor (mutations) + LLM tool definitions.
//!
//! Executes `Action` variants produced by the LLM transition. All
//! world-mutating code and its safety policy live here.
//!
//! W4: tools executes, does NOT observe. Filesystem reads go through
//! `iskin_env::Environment`, not through raw `std::fs`.
//!
//! The `tools` submodule defines the LLM-facing Tool catalog:
//! one file per tool -- definition (name, description, arguments) +
//! handler (execute) live together.

pub mod tools;

use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iskin_types::action::{Action, ActionTier, EditItem};
use iskin_types::traits::{Environment, IskinError, ToolExecutor};
use iskin_types::ActionResult;

/// Maximum file size in bytes for Read.
const READ_FILE_MAX_BYTES: usize = 1_000_000;

/// Maximum wall-clock time for a RunCommand.
const COMMAND_TIMEOUT_SECS: u64 = 30;
/// Maximum number of sentences to store directly in fact text.
const MAX_OUTPUT_SENTENCES: usize = 10;
/// Maximum sleep duration in seconds. Requests above this are clamped.
const MAX_SLEEP_SECONDS: u64 = 300;

fn count_sentences(text: &str) -> usize {
    text.split(['.', '!', '?'])
        .filter(|s| !s.trim().is_empty())
        .count()
}

fn first_n_sentences(text: &str, n: usize) -> String {
    let sentences: Vec<&str> = text
        .split(['.', '!', '?'])
        .filter(|s| !s.trim().is_empty())
        .take(n)
        .collect();
    if sentences.is_empty() {
        String::new()
    } else {
        sentences.join(". ") + "."
    }
}

fn sanitize_filename(cmd: &str) -> String {
    cmd.chars()
        .take(50)
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn truncate_for_error(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        text.to_string()
    } else {
        format!("{}...", &text[..max_len])
    }
}

pub struct ToolExecutorImpl {
    env: Box<dyn Environment + Send>,
    allow_shell_commands: bool,
    bypass_confirmation: bool,
}

impl ToolExecutorImpl {
    pub fn new(env: Box<dyn Environment + Send>, allow_shell_commands: bool) -> Self {
        ToolExecutorImpl {
            env,
            allow_shell_commands,
            bypass_confirmation: false,
        }
    }

    #[cfg(test)]
    pub fn new_with_bypass(env: Box<dyn Environment + Send>, allow_shell_commands: bool) -> Self {
        ToolExecutorImpl {
            env,
            allow_shell_commands,
            bypass_confirmation: true,
        }
    }

    fn handle_read(
        &self,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<ActionResult, IskinError> {
        let content = self.env.read_file(path, READ_FILE_MAX_BYTES)?;
        match (offset, limit) {
            (None, None) => Ok(ActionResult::Read(content)),
            (Some(off), Some(lim)) => {
                let lines: Vec<&str> = content.lines().collect();
                let start = (off as usize).min(lines.len());
                let end = ((off + lim) as usize).min(lines.len());
                Ok(ActionResult::Read(lines[start..end].join("\n")))
            }
            (Some(off), None) => {
                let lines: Vec<&str> = content.lines().collect();
                let start = (off as usize).min(lines.len());
                Ok(ActionResult::Read(lines[start..].join("\n")))
            }
            (None, Some(lim)) => {
                let lines: Vec<&str> = content.lines().take(lim as usize).collect();
                Ok(ActionResult::Read(lines.join("\n")))
            }
        }
    }

    fn handle_write(
        &self,
        path: &str,
        content: &str,
        overwrite: Option<bool>,
    ) -> Result<ActionResult, IskinError> {
        let resolved = self.env.resolve_safe(path)?;
        if resolved.exists() && !overwrite.unwrap_or(false) {
            return Err(IskinError::Tool(format!(
                "File already exists: {path}. Set overwrite: true to replace it."
            )));
        }
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot create parent directories for '{path}': {error}"
                ))
            })?;
        }
        let mut file = std::fs::File::create(&resolved)
            .map_err(|error| IskinError::Tool(format!("cannot create file '{path}': {error}")))?;
        let bytes = content.as_bytes();
        file.write_all(bytes)
            .map_err(|error| IskinError::Tool(format!("cannot write to file '{path}': {error}")))?;
        file.flush()
            .map_err(|error| IskinError::Tool(format!("cannot flush file '{path}': {error}")))?;
        Ok(ActionResult::Write(bytes.len()))
    }

    fn handle_edit(&self, path: &str, edits: &[EditItem]) -> Result<ActionResult, IskinError> {
        let resolved = self.env.resolve_safe(path)?;
        let original = std::fs::read_to_string(&resolved).map_err(|error| {
            IskinError::Tool(format!("cannot read file '{path}' for edit: {error}"))
        })?;
        let mut modified = original.clone();
        let mut edit_count = 0u32;
        for edit in edits {
            let occurrences = modified.matches(&edit.old_text).count();
            if occurrences == 0 {
                return Err(IskinError::Tool(format!(
                    "Edit: old_text '{}' not found in {path}",
                    truncate_for_error(&edit.old_text, 80)
                )));
            }
            if occurrences > 1 {
                return Err(IskinError::Tool(format!(
                    "Edit: old_text '{}' is not unique in {path} (found {occurrences} occurrences)",
                    truncate_for_error(&edit.old_text, 80)
                )));
            }
            modified = modified.replacen(&edit.old_text, &edit.new_text, 1);
            edit_count += 1;
        }
        std::fs::write(&resolved, &modified).map_err(|error| {
            IskinError::Tool(format!("cannot write edited file '{path}': {error}"))
        })?;
        let summary = if edit_count == 1 {
            format!("1 edit applied to {path}")
        } else {
            format!("{edit_count} edits applied to {path}")
        };
        Ok(ActionResult::Edit(summary))
    }

    fn handle_delete(&self, path: &str) -> Result<ActionResult, IskinError> {
        let resolved = self.env.resolve_safe(path)?;
        if !resolved.exists() {
            return Err(IskinError::Tool(format!("File not found: {path}")));
        }
        if resolved.is_dir() {
            std::fs::remove_dir_all(&resolved).map_err(|error| {
                IskinError::Tool(format!("cannot delete directory '{path}': {error}"))
            })?;
        } else {
            std::fs::remove_file(&resolved).map_err(|error| {
                IskinError::Tool(format!("cannot delete file '{path}': {error}"))
            })?;
        }
        Ok(ActionResult::Delete)
    }

    fn classify_tier(&self, action: &Action) -> ActionTier {
        match action {
            Action::Write { path, .. } | Action::Edit { path, .. } => {
                if self.env.resolve_safe(path).is_err() {
                    ActionTier::DestructiveSuspicious
                } else {
                    ActionTier::DestructiveLocal
                }
            }
            other => other.tier(),
        }
    }

    fn handle_run_command(
        &self,
        command: &str,
        cwd: &Option<String>,
    ) -> Result<ActionResult, IskinError> {
        let mut cmd;
        if cfg!(target_os = "windows") {
            cmd = std::process::Command::new("cmd");
            cmd.arg("/c");
        } else {
            cmd = std::process::Command::new("sh");
            cmd.arg("-c");
        }
        if let Some(dir) = cwd {
            let cwd_path = self.env.resolve_safe(dir)?;
            cmd.current_dir(&cwd_path);
        }
        let child = cmd
            .arg(command)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .spawn()
            .map_err(|error| {
                IskinError::Tool(format!("cannot launch command '{command}': {error}"))
            })?;

        let timeout = Duration::from_secs(COMMAND_TIMEOUT_SECS);
        use std::sync::{Arc, Mutex};
        let child_holder = Arc::new(Mutex::new(Some(child)));
        let child_for_thread = Arc::clone(&child_holder);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let child = match child_for_thread.lock() {
                Ok(mut guard) => guard.take(),
                Err(_) => return,
            };
            let Some(child) = child else { return };
            let result = child.wait_with_output();
            let _ = sender.send(result);
        });

        let send_result = receiver.recv_timeout(timeout).map_err(|_elapsed| {
            if let Ok(mut guard) = child_holder.lock() {
                if let Some(mut c) = guard.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            IskinError::Tool(format!(
                "command '{command}' timed out after {COMMAND_TIMEOUT_SECS} seconds"
            ))
        })?;

        let output = send_result.map_err(|error| {
            IskinError::Tool(format!("cannot wait for command '{command}': {error}"))
        })?;
        let raw_stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let exit_code = output.status.code().unwrap_or(-1);

        let (stdout, output_file) = if count_sentences(&raw_stdout) > MAX_OUTPUT_SENTENCES {
            let output_dir = self.env.workspace_root().join(".iskin_outputs");
            std::fs::create_dir_all(&output_dir).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot create output directory '{}': {error}",
                    output_dir.display()
                ))
            })?;
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let safe_name = sanitize_filename(command);
            let path = output_dir.join(format!("{timestamp}_{safe_name}.log"));
            std::fs::write(&path, &raw_stdout).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot write command output to '{}': {error}",
                    path.display()
                ))
            })?;
            let truncated = format!(
                "Output saved to {}. First {} sentences: {}",
                path.display(),
                MAX_OUTPUT_SENTENCES,
                first_n_sentences(&raw_stdout, MAX_OUTPUT_SENTENCES),
            );
            (truncated, Some(path))
        } else {
            (raw_stdout, None)
        };
        Ok(ActionResult::CommandRun {
            stdout,
            stderr,
            exit_code,
            output_file,
        })
    }
}

impl ToolExecutor for ToolExecutorImpl {
    fn execute(&mut self, action: &Action) -> Result<ActionResult, IskinError> {
        if let Action::RunCommand { .. } = action {
            if !self.allow_shell_commands {
                return Err(IskinError::Tool(
                    "RunCommand is disabled (allow_shell_commands = false). \
                     Set allow_shell_commands: true in config to enable shell access."
                        .into(),
                ));
            }
        }
        if !self.bypass_confirmation {
            let tier = self.classify_tier(action);
            if tier == ActionTier::DestructiveSuspicious {
                return Ok(ActionResult::ConfirmationRequired {
                    action: action.clone(),
                    reason: format!(
                        "{} is a destructive action that requires explicit confirmation",
                        action_type_name(action)
                    ),
                });
            }
        }
        match action {
            Action::Read {
                path,
                offset,
                limit,
            } => self.handle_read(path, *offset, *limit),
            Action::Write {
                path,
                content,
                overwrite,
            } => self.handle_write(path, content, *overwrite),
            Action::Edit { path, edits } => self.handle_edit(path, edits),
            Action::RunCommand { command, cwd } => self.handle_run_command(command, cwd),
            Action::Delete { path } => self.handle_delete(path),
            Action::ReportToMain {
                kind_or_status: _,
                text,
            } => Ok(ActionResult::ReportToMain(text.clone())),
            Action::SendMessage { target, text } => Ok(ActionResult::SendMessage(format!(
                "sent to {target}: {text}"
            ))),
            Action::CreatePlan { goal } => Ok(ActionResult::CreatePlan(format!(
                "plan created for: {goal}"
            ))),
            Action::SpawnImpl { goal, files } => {
                let files_desc = files
                    .as_ref()
                    .map(|f| format!(" with files: {}", f.join(", ")))
                    .unwrap_or_default();
                Ok(ActionResult::SpawnImpl(format!(
                    "spawned impl session for: {goal}{files_desc}"
                )))
            }
            Action::Sleep { seconds } => {
                let actual = (*seconds).clamp(1, MAX_SLEEP_SECONDS);
                std::thread::sleep(Duration::from_secs(actual));
                let msg = if *seconds > MAX_SLEEP_SECONDS {
                    format!("slept for {actual} seconds (requested {seconds}, clamped to max {MAX_SLEEP_SECONDS})")
                } else {
                    format!("slept for {actual} seconds")
                };
                Ok(ActionResult::Sleep(msg))
            }
        }
    }
}

fn action_type_name(action: &Action) -> &'static str {
    match action {
        Action::Read { .. } => "read",
        Action::Write { .. } => "write",
        Action::Edit { .. } => "edit",
        Action::RunCommand { .. } => "run_command",
        Action::Delete { .. } => "delete",
        Action::ReportToMain { .. } => "report_to_main",
        Action::SendMessage { .. } => "send_message",
        Action::CreatePlan { .. } => "create_plan",
        Action::SpawnImpl { .. } => "spawn_impl",
        Action::Sleep { .. } => "sleep",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use iskin_types::traits::Environment;
    use iskin_types::FileEntry;

    struct MockEnvironment {
        files: std::collections::HashMap<String, String>,
        directories: std::collections::HashMap<String, Vec<FileEntry>>,
    }

    impl MockEnvironment {
        fn new() -> Self {
            MockEnvironment {
                files: std::collections::HashMap::new(),
                directories: std::collections::HashMap::new(),
            }
        }
        fn with_file(mut self, path: &str, content: &str) -> Self {
            self.files.insert(path.to_string(), content.to_string());
            self
        }
        #[allow(dead_code)]
        fn with_directory(mut self, path: &str, entries: Vec<FileEntry>) -> Self {
            self.directories.insert(path.to_string(), entries);
            self
        }
    }

    impl Environment for MockEnvironment {
        fn observe(&self) -> Result<Vec<iskin_types::Fact>, IskinError> {
            Ok(Vec::new())
        }
        fn read_file(&self, path: &str, _max_bytes: usize) -> Result<String, IskinError> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| IskinError::Env(format!("mock: no such file '{path}'")))
        }
        fn list_directory(&self, path: &str) -> Result<Vec<FileEntry>, IskinError> {
            self.directories
                .get(path)
                .cloned()
                .ok_or_else(|| IskinError::Env(format!("mock: no such directory '{path}'")))
        }
        fn file_exists(&self, path: &str) -> bool {
            self.files.contains_key(path)
        }
        fn file_metadata(&self, _path: &str) -> Result<iskin_types::FileMetadata, IskinError> {
            Err(IskinError::Env(
                "mock: file_metadata not implemented".into(),
            ))
        }
        fn resolve_safe(&self, relative_path: &str) -> Result<PathBuf, IskinError> {
            Ok(self.workspace_root().join(relative_path))
        }
        fn workspace_root(&self) -> &PathBuf {
            static ROOT: std::sync::LazyLock<PathBuf> =
                std::sync::LazyLock::new(|| PathBuf::from("/tmp/mock-iskin-root"));
            &ROOT
        }
    }

    fn real_env(root: &std::path::Path) -> iskin_env::Env {
        iskin_env::Env::new(root.to_path_buf())
    }

    fn executor_with_file(path: &str, content: &str) -> (ToolExecutorImpl, tempfile::TempDir) {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = MockEnvironment::new().with_file(path, content);
        let executor = ToolExecutorImpl::new_with_bypass(Box::new(mock_env), true);
        (executor, temp_dir)
    }

    #[test]
    fn test_read() {
        let (mut executor, _temp_dir) = executor_with_file("hello.txt", "Hello, IskIn!");
        let result = executor
            .execute(&Action::Read {
                path: "hello.txt".into(),
                offset: None,
                limit: None,
            })
            .expect("read should succeed");
        assert_eq!(result, ActionResult::Read("Hello, IskIn!".to_string()));
    }

    #[test]
    fn test_read_with_offset_limit() {
        let content = "line1\nline2\nline3\nline4\nline5";
        let (mut executor, _temp_dir) = executor_with_file("lines.txt", content);
        let result = executor
            .execute(&Action::Read {
                path: "lines.txt".into(),
                offset: Some(1),
                limit: Some(2),
            })
            .expect("read with offset/limit should succeed");
        assert_eq!(result, ActionResult::Read("line2\nline3".to_string()));
    }

    #[test]
    fn test_read_non_existent() {
        let (mut executor, _temp_dir) = executor_with_file("exists.txt", "ok");
        let result = executor.execute(&Action::Read {
            path: "ghost.txt".into(),
            offset: None,
            limit: None,
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("ghost.txt"));
    }

    #[test]
    fn test_write() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Write {
                path: "output.txt".into(),
                content: "hello world".into(),
                overwrite: None,
            })
            .expect("write should succeed");
        assert_eq!(result, ActionResult::Write(11));
        assert_eq!(
            fs::read_to_string(root.join("output.txt")).unwrap(),
            "hello world"
        );
    }

    #[test]
    fn test_write_nested_path() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Write {
                path: "subdir/nested/file.txt".into(),
                content: "nested".into(),
                overwrite: None,
            })
            .expect("write should succeed");
        assert_eq!(result, ActionResult::Write(6));
        assert_eq!(
            fs::read_to_string(root.join("subdir/nested/file.txt")).unwrap(),
            "nested"
        );
    }

    #[test]
    fn test_edit_single() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        fs::write(root.join("edit.txt"), "hello world\n").unwrap();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Edit {
                path: "edit.txt".into(),
                edits: vec![EditItem {
                    old_text: "hello".into(),
                    new_text: "goodbye".into(),
                }],
            })
            .expect("edit should succeed");
        assert!(
            matches!(result, ActionResult::Edit(ref s) if s.contains("1 edit")),
            "got: {result:?}"
        );
        assert_eq!(
            fs::read_to_string(root.join("edit.txt")).unwrap(),
            "goodbye world\n"
        );
    }

    #[test]
    fn test_edit_old_text_not_found() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        fs::write(root.join("edit.txt"), "hello world\n").unwrap();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor.execute(&Action::Edit {
            path: "edit.txt".into(),
            edits: vec![EditItem {
                old_text: "nonexistent".into(),
                new_text: "something".into(),
            }],
        });
        assert!(result.is_err() && result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn test_edit_old_text_not_unique() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        fs::write(root.join("edit.txt"), "hello hello\n").unwrap();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor.execute(&Action::Edit {
            path: "edit.txt".into(),
            edits: vec![EditItem {
                old_text: "hello".into(),
                new_text: "world".into(),
            }],
        });
        assert!(result.is_err() && result.unwrap_err().to_string().contains("not unique"));
    }

    #[test]
    fn test_delete_existing_file() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let fp = root.join("del.txt");
        fs::write(&fp, "garbage").unwrap();
        assert!(fp.exists());
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Delete {
                path: "del.txt".into(),
            })
            .expect("delete should succeed");
        assert_eq!(result, ActionResult::Delete);
        assert!(!fp.exists());
    }

    #[test]
    fn test_delete_nonexistent_file() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor.execute(&Action::Delete {
            path: "ghost.txt".into(),
        });
        assert!(result.is_err() && result.unwrap_err().to_string().contains("not found"));
    }

    #[test]
    fn test_run_command() {
        let _t = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new_with_bypass(mock_env, true);
        let result = executor
            .execute(&Action::RunCommand {
                command: "echo hello".into(),
                cwd: None,
            })
            .expect("run_command should succeed");
        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                ..
            } => {
                assert!(stdout.contains("hello"));
                assert!(stderr.is_empty());
                assert_eq!(exit_code, 0);
            }
            other => panic!("expected CommandRun, got {other:?}"),
        }
    }

    #[test]
    fn test_run_command_stderr() {
        let _t = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new_with_bypass(mock_env, true);
        let result = executor
            .execute(&Action::RunCommand {
                command: "echo error >&2".into(),
                cwd: None,
            })
            .expect("run_command should succeed");
        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                ..
            } => {
                assert!(stdout.is_empty());
                assert!(stderr.contains("error"));
                assert_eq!(exit_code, 0);
            }
            other => panic!("expected CommandRun, got {other:?}"),
        }
    }

    #[test]
    fn test_run_command_nonzero_exit() {
        let _t = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new_with_bypass(mock_env, true);
        let result = executor
            .execute(&Action::RunCommand {
                command: "exit 42".into(),
                cwd: None,
            })
            .expect("run_command should succeed");
        match result {
            ActionResult::CommandRun { exit_code, .. } => {
                assert_eq!(exit_code, 42);
                assert!(!result.is_success());
            }
            other => panic!("expected CommandRun, got {other:?}"),
        }
    }

    #[test]
    fn run_command_disabled_when_flag_false() {
        let _t = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new_with_bypass(mock_env, false);
        let result = executor.execute(&Action::RunCommand {
            command: "echo hello".into(),
            cwd: None,
        });
        assert!(result.is_err() && result.unwrap_err().to_string().contains("disabled"));
    }

    #[test]
    fn run_command_allowed_when_flag_true() {
        let _t = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new_with_bypass(mock_env, true);
        assert!(executor
            .execute(&Action::RunCommand {
                command: "echo hello".into(),
                cwd: None
            })
            .is_ok());
    }

    #[test]
    fn test_report_to_main_solved() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::ReportToMain {
                kind_or_status: "solved".into(),
                text: "completed".into(),
            })
            .expect("ReportToMain should succeed");
        assert_eq!(result, ActionResult::ReportToMain("completed".to_string()));
        assert!(result.is_success());
    }

    #[test]
    fn test_report_to_main_need_info() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::ReportToMain {
                kind_or_status: "need_info".into(),
                text: "which file?".into(),
            })
            .expect("ReportToMain should succeed");
        assert!(result.is_success() && result.summary().contains("which file?"));
    }

    #[test]
    fn test_report_to_main_failed() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::ReportToMain {
                kind_or_status: "failed".into(),
                text: "permission denied".into(),
            })
            .expect("ReportToMain should succeed");
        assert!(result.is_success() && result.summary().contains("permission denied"));
    }

    #[test]
    fn test_send_message() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::SendMessage {
                target: "main".into(),
                text: "need help".into(),
            })
            .expect("SendMessage should succeed");
        assert!(result.is_success() && result.summary().contains("need help"));
    }

    #[test]
    fn test_sleep_basic() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let start = std::time::Instant::now();
        let result = executor
            .execute(&Action::Sleep { seconds: 1 })
            .expect("Sleep should succeed");
        assert!(result.is_success() && start.elapsed().as_millis() >= 500);
    }

    #[test]
    fn test_create_plan() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::CreatePlan {
                goal: "build stuff".into(),
            })
            .expect("CreatePlan");
        assert!(result.is_success() && result.summary().contains("build stuff"));
    }

    #[test]
    fn test_spawn_impl() {
        let (mut executor, _t) = executor_with_file("x.txt", "x");
        let result = executor
            .execute(&Action::SpawnImpl {
                goal: "build stuff".into(),
                files: Some(vec!["Cargo.toml".into()]),
            })
            .expect("SpawnImpl");
        assert!(
            result.is_success()
                && result.summary().contains("build stuff")
                && result.summary().contains("Cargo.toml")
        );
    }

    #[test]
    fn test_write_path_escape_rejected() {
        let temp_dir = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor.execute(&Action::Write {
            path: "../../etc/hosts".into(),
            content: "evil".into(),
            overwrite: None,
        });
        assert!(result.is_err() && result.unwrap_err().to_string().contains("escape"));
    }

    #[test]
    fn test_write_refuses_overwrite_without_flag() {
        let temp_dir = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        executor
            .execute(&Action::Write {
                path: "ov.txt".into(),
                content: "old".into(),
                overwrite: None,
            })
            .unwrap();
        let result = executor.execute(&Action::Write {
            path: "ov.txt".into(),
            content: "new".into(),
            overwrite: None,
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("already exists") && err.contains("overwrite"));
    }

    #[test]
    fn test_write_overwrites_existing_with_flag() {
        let temp_dir = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let root = temp_dir.path().to_path_buf();
        let fp = root.join("ov2.txt");
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        executor
            .execute(&Action::Write {
                path: "ov2.txt".into(),
                content: "old".into(),
                overwrite: None,
            })
            .unwrap();
        assert_eq!(fs::read_to_string(&fp).unwrap(), "old");
        executor
            .execute(&Action::Write {
                path: "ov2.txt".into(),
                content: "new".into(),
                overwrite: Some(true),
            })
            .unwrap();
        assert_eq!(fs::read_to_string(&fp).unwrap(), "new");
    }

    #[test]
    fn test_write_empty_content() {
        let temp_dir = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let root = temp_dir.path().to_path_buf();
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Write {
                path: "empty.txt".into(),
                content: "".into(),
                overwrite: None,
            })
            .unwrap();
        assert_eq!(result, ActionResult::Write(0));
        assert_eq!(fs::read_to_string(root.join("empty.txt")).unwrap(), "");
    }

    #[test]
    fn test_write_very_long_content() {
        let temp_dir = tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed");
        let root = temp_dir.path().to_path_buf();
        let long_content = "0123456789".repeat(102_400);
        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new_with_bypass(Box::new(env), true);
        let result = executor
            .execute(&Action::Write {
                path: "long.txt".into(),
                content: long_content.clone(),
                overwrite: None,
            })
            .unwrap();
        assert_eq!(result, ActionResult::Write(long_content.len()));
        let on_disk = fs::read_to_string(root.join("long.txt")).unwrap();
        assert_eq!(on_disk.len(), long_content.len());
    }

    #[test]
    fn count_sentences_correct() {
        assert_eq!(count_sentences("One. Two. Three."), 3);
        assert_eq!(count_sentences("Hello world"), 1);
        assert_eq!(count_sentences(""), 0);
    }
}
