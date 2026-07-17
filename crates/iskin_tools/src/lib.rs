//! iskin_tools — action executor (mutations).
//!
//! Executes `Action` variants produced by the LLM transition. All
//! world-mutating code and its safety policy live here.
//!
//! W4: tools executes, does NOT observe. Filesystem reads go through
//! `iskin_env::Environment`, not through raw `std::fs`.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use iskin_types::action::Action;
use iskin_types::traits::{Environment, IskinError, ToolExecutor};
use iskin_types::ActionResult;

/// Maximum file size in bytes for ReadFile.
const READ_FILE_MAX_BYTES: usize = 1_000_000;

/// Maximum wall-clock time for a RunCommand.
const COMMAND_TIMEOUT_SECS: u64 = 30;
/// Maximum number of sentences to store directly in fact text.
/// Output longer than this is truncated and saved to a file instead.
const MAX_OUTPUT_SENTENCES: usize = 10;

/// Count sentences by splitting on `.`, `!`, `?`.
fn count_sentences(text: &str) -> usize {
    text.split(['.', '!', '?'])
        .filter(|s| !s.trim().is_empty())
        .count()
}

/// Return the first N sentences joined with ". ".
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

/// Sanitize a command string into a safe filename fragment.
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
/// Executes `Action` variants with sandboxed filesystem access.
///
/// Reads go through the injected `Environment` (observation). Writes
/// go directly to the filesystem but are sandboxed to the workspace
/// root using the same path-validation logic as `iskin_env`.
pub struct ToolExecutorImpl {
    env: Box<dyn Environment>,
    workspace_root: PathBuf,
    /// Canonical form of workspace_root for prefix-based escape checks.
    resolved_root: PathBuf,
    /// Whether RunCommand is allowed. Defaults to `false` for safety.
    allow_shell_commands: bool,
}

impl ToolExecutorImpl {
    /// Create a new tool executor with the given environment observer
    /// and workspace root.
    ///
    /// The root is canonicalized eagerly. If canonicalization fails
    /// (e.g. the path does not exist yet), the raw path is kept as-is
    /// and individual operations will produce clear errors.
    pub fn new(
        env: Box<dyn Environment>,
        workspace_root: PathBuf,
        allow_shell_commands: bool,
    ) -> Self {
        let resolved_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.clone());
        ToolExecutorImpl {
            env,
            workspace_root,
            resolved_root,
            allow_shell_commands,
        }
    }

    // ── path sandboxing ────────────────────────────────────────────────

    /// Resolve a relative path against the workspace root and validate
    /// that it stays within the root. Rejects directory-traversal
    /// escapes (`../`, symlinks outside the root, etc.).
    ///
    /// Existing paths are canonicalized directly. Non-existent paths —
    /// e.g. files about to be created by WriteFile — are resolved by
    /// canonicalizing their deepest **existing** ancestor and re-appending
    /// the non-existent remainder. `canonicalize()` fails on paths that do
    /// not exist, so calling it on the full candidate would wrongly reject
    /// every new file as an escape.
    fn resolve_safe(&self, relative_path: &str) -> Result<PathBuf, IskinError> {
        let candidate = self.workspace_root.join(relative_path);

        // Fast path: the full path exists — canonicalize it directly.
        // This is the most reliable check (symlinks, `..`, drive prefixes).
        let canonical_candidate = if let Ok(canonical) = candidate.canonicalize() {
            canonical
        } else {
            // The path does not exist yet. Walk up to the deepest existing
            // ancestor, canonicalize it, then re-append the remainder.
            let mut existing = candidate.clone();
            loop {
                if existing.exists() {
                    break;
                }
                existing = match existing.parent() {
                    Some(parent) => parent.to_path_buf(),
                    None => {
                        return Err(IskinError::Tool(format!(
                            "path escape rejected: '{}' has no existing ancestor",
                            relative_path,
                        )))
                    }
                };
            }

            let canonical_existing = existing.canonicalize().map_err(|error| {
                IskinError::Tool(format!("cannot resolve '{}': {}", relative_path, error))
            })?;

            let remainder = candidate.strip_prefix(&existing).map_err(|_| {
                IskinError::Tool(format!(
                    "path escape rejected: '{}' resolves outside workspace root",
                    relative_path,
                ))
            })?;

            // The non-existent remainder cannot contain symlinks, but it
            // could still contain `..` components — reject those outright.
            if remainder
                .components()
                .any(|component| component == std::path::Component::ParentDir)
            {
                return Err(IskinError::Tool(format!(
                    "path escape rejected: '{}' contains parent-dir components \
                     in a non-existent path",
                    relative_path,
                )));
            }

            canonical_existing.join(remainder)
        };

        if !canonical_candidate.starts_with(&self.resolved_root) {
            return Err(IskinError::Tool(format!(
                "path escape rejected: '{}' resolves outside workspace root",
                relative_path,
            )));
        }

        Ok(canonical_candidate)
    }

    // ── action handlers ────────────────────────────────────────────────

    fn handle_read_file(&self, path: &str) -> Result<ActionResult, IskinError> {
        let content = self.env.read_file(path, READ_FILE_MAX_BYTES)?;
        Ok(ActionResult::ReadFile(content))
    }

    fn handle_write_file(&self, path: &str, content: &str) -> Result<ActionResult, IskinError> {
        let resolved = self.resolve_safe(path)?;

        // Create parent directories if they do not exist. The path
        // has already passed sandbox validation, so this is safe.
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot create parent directories for '{}': {}",
                    path, error,
                ))
            })?;
        }

        let mut file = std::fs::File::create(&resolved).map_err(|error| {
            IskinError::Tool(format!("cannot create file '{}': {}", path, error,))
        })?;

        // `write_all` guarantees the entire buffer is written (or an
        // error is returned), unlike `write` which may silently perform
        // a partial write.
        let bytes = content.as_bytes();
        file.write_all(bytes).map_err(|error| {
            IskinError::Tool(format!("cannot write to file '{}': {}", path, error,))
        })?;

        // Flush ensures the content reaches the disk before we return.
        file.flush().map_err(|error| {
            IskinError::Tool(format!("cannot flush file '{}': {}", path, error,))
        })?;

        Ok(ActionResult::WriteFile(bytes.len()))
    }

    fn handle_list_directory(&self, path: &str) -> Result<ActionResult, IskinError> {
        let entries = self.env.list_directory(path)?;
        Ok(ActionResult::ListDirectory(entries))
    }

    fn handle_run_command(&self, command: &str) -> Result<ActionResult, IskinError> {
        if !self.allow_shell_commands {
            return Err(IskinError::Tool(
                "RunCommand is disabled (allow_shell_commands = false). \
                 Set allow_shell_commands: true in config to enable shell access."
                    .into(),
            ));
        }

        let mut cmd;
        if cfg!(target_os = "windows") {
            cmd = std::process::Command::new("cmd");
            cmd.arg("/c");
        } else {
            cmd = std::process::Command::new("sh");
            cmd.arg("-c");
        }
        let child = cmd
            .arg(command)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .spawn()
            .map_err(|error| {
                IskinError::Tool(format!("cannot launch command '{}': {}", command, error,))
            })?;

        let timeout = Duration::from_secs(COMMAND_TIMEOUT_SECS);

        // Owned child handle so the timeout path can kill it.
        use std::sync::{Arc, Mutex};
        let child_holder = Arc::new(Mutex::new(Some(child)));
        let child_for_thread = Arc::clone(&child_holder);

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // Lock the mutex. If it is poisoned (e.g. the main thread
            // panicked during the timeout kill), there is nothing we
            // can do — exit silently instead of panicking in a
            // detached thread.
            let child = match child_for_thread.lock() {
                Ok(mut guard) => guard.take(),
                Err(_) => return,
            };
            // If the child was already killed and taken by the
            // timeout path, there is nothing to wait on.
            let child = match child {
                Some(child) => child,
                None => return,
            };
            let result = child.wait_with_output();
            let _ = sender.send(result);
        });

        let send_result = receiver.recv_timeout(timeout).map_err(|_elapsed| {
            // Kill the child process on timeout to avoid resource leak (P17).
            if let Ok(mut guard) = child_holder.lock() {
                if let Some(mut c) = guard.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            IskinError::Tool(format!(
                "command '{}' timed out after {} seconds",
                command, COMMAND_TIMEOUT_SECS,
            ))
        })?;

        let output = send_result.map_err(|error| {
            IskinError::Tool(format!("cannot wait for command '{}': {}", command, error,))
        })?;

        let raw_stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        // -1 sentinel: status.code() returns None when child killed by signal
        let exit_code = output.status.code().unwrap_or(-1);

        let (stdout, output_file) = if count_sentences(&raw_stdout) > MAX_OUTPUT_SENTENCES {
            // Write full output to a file under .iskin_outputs/
            let output_dir = self.env.workspace_root().join(".iskin_outputs");
            std::fs::create_dir_all(&output_dir).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot create output directory '{}': {}",
                    output_dir.display(),
                    error,
                ))
            })?;
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let safe_name = sanitize_filename(command);
            let path = output_dir.join(format!("{}_{}.log", timestamp, safe_name));
            std::fs::write(&path, &raw_stdout).map_err(|error| {
                IskinError::Tool(format!(
                    "cannot write command output to '{}': {}",
                    path.display(),
                    error,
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
        match action {
            Action::ReadFile { path } => self.handle_read_file(path),
            Action::WriteFile { path, content } => self.handle_write_file(path, content),
            Action::ListDirectory { path } => self.handle_list_directory(path),
            Action::RunCommand { command } => self.handle_run_command(command),
            Action::NoOp => Ok(ActionResult::NoOp),
        }
    }
}

// ── tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::fs;

    use iskin_types::traits::Environment;
    use iskin_types::FileEntry;

    use super::*;

    /// Minimal mock Environment for tests.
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
                .ok_or_else(|| IskinError::Env(format!("mock: no such file '{}'", path)))
        }

        fn list_directory(&self, path: &str) -> Result<Vec<FileEntry>, IskinError> {
            self.directories
                .get(path)
                .cloned()
                .ok_or_else(|| IskinError::Env(format!("mock: no such directory '{}'", path)))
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
            // Mock: join with root — real sandboxing is tested in iskin_env.
            Ok(self.workspace_root().join(relative_path))
        }

        fn workspace_root(&self) -> &PathBuf {
            static ROOT: std::sync::LazyLock<PathBuf> =
                std::sync::LazyLock::new(|| PathBuf::from("/tmp/mock-iskin-root"));
            &ROOT
        }
    }

    /// Build a real `iskin_env::Env` for tests that need filesystem sandboxing.
    fn real_env(root: &std::path::Path) -> iskin_env::Env {
        iskin_env::Env::new(root.to_path_buf())
    }

    /// Build a ToolExecutorImpl with a MockEnvironment that knows about
    /// the given file.
    fn executor_with_file(path: &str, content: &str) -> (ToolExecutorImpl, tempfile::TempDir) {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = MockEnvironment::new().with_file(path, content);
        let executor = ToolExecutorImpl::new(Box::new(mock_env), root, true);

        (executor, temp_dir)
    }

    /// Build a ToolExecutorImpl with a MockEnvironment that knows about
    /// the given directory listing.
    fn executor_with_dir(
        path: &str,
        entries: Vec<FileEntry>,
    ) -> (ToolExecutorImpl, tempfile::TempDir) {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = MockEnvironment::new().with_directory(path, entries);
        let executor = ToolExecutorImpl::new(Box::new(mock_env), root, true);

        (executor, temp_dir)
    }

    #[test]
    fn test_read_file() {
        let (mut executor, _temp_dir) = executor_with_file("hello.txt", "Hello, IskIn!");

        let result = executor
            .execute(&Action::ReadFile {
                path: "hello.txt".to_string(),
            })
            .expect("read_file should succeed");

        assert_eq!(result, ActionResult::ReadFile("Hello, IskIn!".to_string()));
    }

    #[test]
    fn test_read_file_non_existent() {
        let (mut executor, _temp_dir) = executor_with_file("exists.txt", "ok");

        let result = executor.execute(&Action::ReadFile {
            path: "ghost.txt".to_string(),
        });

        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("ghost.txt"));
    }

    // ── WriteFile ────────────────────────────────────────────────────

    #[test]
    fn test_write_file() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root.clone(), true);

        let result = executor
            .execute(&Action::WriteFile {
                path: "output.txt".to_string(),
                content: "hello world".to_string(),
            })
            .expect("write_file should succeed");

        assert_eq!(result, ActionResult::WriteFile(11));

        // Verify the file was actually written.
        let file_path = root.join("output.txt");
        let written_content = fs::read_to_string(&file_path).expect("file should exist");
        assert_eq!(written_content, "hello world");
    }

    #[test]
    fn test_write_file_nested_path() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root.clone(), true);

        let result = executor
            .execute(&Action::WriteFile {
                path: "subdir/nested/file.txt".to_string(),
                content: "nested".to_string(),
            })
            .expect("write_file should succeed");

        assert_eq!(result, ActionResult::WriteFile(6));

        let file_path = root.join("subdir/nested/file.txt");
        let written_content = fs::read_to_string(&file_path).expect("file should exist");
        assert_eq!(written_content, "nested");
    }

    // ── ListDirectory ────────────────────────────────────────────────

    #[test]
    fn test_list_directory() {
        let entries = vec![
            FileEntry {
                name: "alpha.txt".to_string(),
                path: "alpha.txt".to_string(),
                is_directory: false,
                size_bytes: 10,
            },
            FileEntry {
                name: "subdir".to_string(),
                path: "subdir".to_string(),
                is_directory: true,
                size_bytes: 4096,
            },
        ];
        let (mut executor, _temp_dir) = executor_with_dir(".", entries.clone());

        let result = executor
            .execute(&Action::ListDirectory {
                path: ".".to_string(),
            })
            .expect("list_directory should succeed");

        assert_eq!(result, ActionResult::ListDirectory(entries));
    }

    // ── RunCommand ───────────────────────────────────────────────────

    #[test]
    fn test_run_command() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root, true);

        let result = executor
            .execute(&Action::RunCommand {
                command: "echo hello".to_string(),
            })
            .expect("run_command should succeed");

        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                output_file: _,
            } => {
                assert!(stdout.contains("hello"));
                assert!(stderr.is_empty());
                assert_eq!(exit_code, 0);
            }
            other => panic!("expected CommandRun variant, got {:?}", other),
        }
    }

    #[test]
    fn test_run_command_stderr() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root, true);

        let result = executor
            .execute(&Action::RunCommand {
                command: "echo error >&2".to_string(),
            })
            .expect("run_command should succeed");

        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                output_file: _,
            } => {
                assert!(stdout.is_empty());
                assert!(stderr.contains("error"));
                assert_eq!(exit_code, 0);
            }
            other => panic!("expected CommandRun variant, got {:?}", other),
        }
    }

    /// Regression: the detached wait thread in `handle_run_command` must not
    /// panic when the mutex is poisoned or the child has already been taken
    /// by the timeout kill path.
    #[test]
    fn run_command_kill_thread_is_panic_safe() {
        use std::process::Command;
        use std::sync::{Arc, Mutex};

        // Spawn a child that sleeps long enough for us to kill it.
        let mut cmd = if cfg!(target_os = "windows") {
            let mut c = Command::new("cmd");
            c.arg("/c").arg("timeout /t 30 /nobreak");
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg("sleep 30");
            c
        };
        let child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("failed to spawn sleep command");

        let child_holder = Arc::new(Mutex::new(Some(child)));
        let child_for_thread = Arc::clone(&child_holder);

        // Simulate the timeout path: kill and take the child before the
        // detached thread gets to it.
        {
            let mut guard = child_holder
                .lock()
                .expect("lock should succeed before kill");
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }

        // The detached thread must handle None gracefully — no panic.
        let handle = std::thread::spawn(move || {
            let child = match child_for_thread.lock() {
                Ok(mut guard) => guard.take(),
                Err(_) => return,
            };
            if let Some(child) = child {
                let _ = child.wait_with_output();
            }
        });

        handle.join().expect("detached thread should not panic");
    }

    #[test]
    fn test_run_command_nonzero_exit() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root, true);

        let result = executor
            .execute(&Action::RunCommand {
                command: "exit 42".to_string(),
            })
            .expect("run_command should succeed (action executed)");

        match result {
            ActionResult::CommandRun { exit_code, .. } => {
                assert_eq!(exit_code, 42);
                assert!(!result.is_success());
            }
            other => panic!("expected CommandRun variant, got {:?}", other),
        }
    }

    // ── RunCommand safety flag ────────────────────────────────────────

    #[test]
    fn run_command_disabled_when_flag_false() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), false);

        let result = executor.execute(&Action::RunCommand {
            command: "echo hello".to_string(),
        });
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("disabled"));
    }

    #[test]
    fn run_command_allowed_when_flag_true() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);

        let result = executor.execute(&Action::RunCommand {
            command: "echo hello".to_string(),
        });
        assert!(result.is_ok());
    }

    // ── NoOp ─────────────────────────────────────────────────────────

    #[test]
    fn test_noop() {
        let (mut executor, _temp_dir) = executor_with_file("x.txt", "x");

        let result = executor
            .execute(&Action::NoOp)
            .expect("noop should succeed");

        assert_eq!(result, ActionResult::NoOp);
        assert!(result.is_success());
        assert!(result.summary().is_empty());
    }

    // ── path escape rejection ────────────────────────────────────────

    #[test]
    fn test_write_file_path_escape_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root, true);

        let result = executor.execute(&Action::WriteFile {
            path: "../../etc/hosts".to_string(),
            content: "evil".to_string(),
        });

        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape"),
            "expected 'escape' in error, got: {}",
            error_message,
        );
    }

    #[test]
    fn test_write_file_path_escape_with_dot_dot_slash() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root, true);

        let result = executor.execute(&Action::WriteFile {
            path: "../../../etc/hosts".to_string(),
            content: "evil".to_string(),
        });

        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected path escape error, got: {}",
            error_message,
        );
    }

    // ── WriteFile edge cases ───────────────────────────────────

    #[test]
    fn test_write_file_overwrites_existing() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let file_path = root.join("overwrite.txt");

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root.clone(), true);

        executor
            .execute(&Action::WriteFile {
                path: "overwrite.txt".to_string(),
                content: "old".to_string(),
            })
            .expect("first write_file should succeed");
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "old");

        executor
            .execute(&Action::WriteFile {
                path: "overwrite.txt".to_string(),
                content: "new".to_string(),
            })
            .expect("second write_file should succeed");
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "new");
    }

    #[test]
    fn test_write_file_empty_content() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let file_path = root.join("empty.txt");

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root.clone(), true);

        let result = executor
            .execute(&Action::WriteFile {
                path: "empty.txt".to_string(),
                content: "".to_string(),
            })
            .expect("write_file with empty content should succeed");

        assert_eq!(result, ActionResult::WriteFile(0));
        assert!(file_path.exists());
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "");
    }

    #[test]
    fn test_write_file_very_long_content() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        let file_path = root.join("long.txt");

        // 1 MB of repeating text — `write()` is not guaranteed to
        // consume the entire buffer, so the production code must either
        // call `write_all` or loop; this test verifies the contract.
        let long_content = "0123456789".repeat(102_400); // 1,024,000 bytes

        let mock_env = Box::new(MockEnvironment::new());
        let mut executor = ToolExecutorImpl::new(mock_env, root.clone(), true);

        let result = executor
            .execute(&Action::WriteFile {
                path: "long.txt".to_string(),
                content: long_content.clone(),
            })
            .expect("write_file of 1MB content should succeed");

        assert_eq!(result, ActionResult::WriteFile(long_content.len()));
        let on_disk = fs::read_to_string(&file_path).expect("file should exist");
        assert_eq!(on_disk.len(), long_content.len());
        assert_eq!(on_disk, long_content);
    }

    // ── resolve_safe (non-existent paths) ────────────────────────

    #[test]
    fn resolve_safe_nonexistent_file() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);

        let resolved = executor
            .resolve_safe("Cargo.toml")
            .expect("resolve_safe should succeed for a non-existent file");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert!(resolved.starts_with(&canonical_root));
        assert_eq!(resolved.file_name().unwrap(), "Cargo.toml");
    }

    #[test]
    fn resolve_safe_nonexistent_nested_path() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);

        let resolved = executor
            .resolve_safe("src/main.rs")
            .expect("resolve_safe should succeed for a non-existent nested path");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root.join("src/main.rs"));
    }

    #[test]
    fn resolve_safe_new_file_in_existing_subdir() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        fs::create_dir(root.join("src")).expect("mkdir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, root, true);
        let resolved = executor
            .resolve_safe("src/main.rs")
            .expect("resolve_safe should succeed for new file in existing subdir");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root.join("src/main.rs"));
    }

    #[test]
    fn resolve_safe_escape_through_nonexistent_dir_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);
        let result = executor.resolve_safe("ghost/../../escape.txt");
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected path escape error, got: {}",
            error_message,
        );
    }

    #[test]
    fn resolve_safe_absolute_path_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);
        let result = executor.resolve_safe("/etc/passwd");
        assert!(result.is_err());
    }

    #[test]
    fn resolve_safe_empty_path_resolves_to_root() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let mock_env = Box::new(MockEnvironment::new());
        let executor = ToolExecutorImpl::new(mock_env, temp_dir.path().to_path_buf(), true);
        let resolved = executor
            .resolve_safe("")
            .expect("resolve_safe should succeed for empty path");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root);
    }

    // ── unknown action (not supported by M1) ─────────────────────────
    // All Action variants are now handled exhaustively — the compiler
    // enforces this. The "unsupported action" test verifies that
    // adding a new variant without a handler is a compile error.
    // Since Rust match exhaustiveness already provides this guarantee,
    // this test is intentionally omitted (P23: no dead code).

    // ── sentence counting ────────────────────────────────────────────

    #[test]
    fn count_sentences_correct() {
        assert_eq!(count_sentences("One. Two. Three."), 3);
        assert_eq!(count_sentences("Hello world"), 1);
        assert_eq!(count_sentences(""), 0);
        assert_eq!(count_sentences("First! Second? Third. Fourth."), 4);
    }

    // ── large output truncation ──────────────────────────────────────

    #[test]
    fn large_output_truncated_in_stdout() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        // Generate output with >10 sentences.
        let mut sentences = Vec::new();
        for i in 1..=15 {
            sentences.push(format!("This is sentence number {}.", i));
        }
        let command = format!("echo '{}'", sentences.join(" "));

        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new(Box::new(env), root, true);

        let result = executor
            .execute(&Action::RunCommand { command })
            .expect("run_command should succeed");

        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                output_file,
            } => {
                assert!(stderr.is_empty());
                assert_eq!(exit_code, 0);

                // stdout should be truncated — contains the reference note.
                assert!(stdout.contains("Output saved to"));
                assert!(stdout.contains("First 10 sentences:"));
                assert!(!stdout.contains("sentence number 15"));

                // output_file should be set and exist.
                assert!(output_file.is_some());
                let file_path = output_file.unwrap();
                assert!(file_path.exists());

                // Saved file should contain the full output.
                let saved = fs::read_to_string(&file_path).expect("output file should exist");
                assert!(saved.contains("sentence number 15"));
            }
            other => panic!("expected CommandRun variant, got {:?}", other),
        }
    }

    #[test]
    fn small_output_not_truncated() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_tools_test").expect("failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        let env = real_env(&root);
        let mut executor = ToolExecutorImpl::new(Box::new(env), root, true);

        let result = executor
            .execute(&Action::RunCommand {
                command: "echo 'hello world'".to_string(),
            })
            .expect("run_command should succeed");

        match result {
            ActionResult::CommandRun {
                stdout,
                stderr,
                exit_code,
                output_file,
            } => {
                assert!(stdout.contains("hello world"));
                assert!(!stdout.contains("Output saved to"));
                assert!(stderr.is_empty());
                assert_eq!(exit_code, 0);
                assert!(output_file.is_none());
            }
            other => panic!("expected CommandRun variant, got {:?}", other),
        }
    }
}
