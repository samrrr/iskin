//! iskin_config -- process-wide infrastructure paths (M4.1 simplified).
//!
//! M4.1 replaces the old `WorkspacePaths` global mutex with simple
//! `static` constants set once in `main()`. No locking, no guard,
//! no reset -- set once, read many times.

use std::path::PathBuf;
use std::sync::OnceLock;

use iskin_logger::ExpectLog;

/// Resolved storage directory (transcripts, cache, log).
static STORAGE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Resolved workspace directory (project files).
static WORKSPACE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Whether sessions may execute shell commands (`run_command`).
///
/// Set once from `main()` out of `storage/config/api.json`
/// (`allow_shell_commands`). Unset means allowed: reading code in this project
/// means running scripts, so a library or test that never configures this must
/// not end up with blind sessions.
///
/// This is a coarse off-switch, **not** a sandbox: `run_command` runs `sh -c`
/// unconfined when enabled. Turning it off stops the tool from running at all;
/// it does not contain what runs.
static SHELL_ALLOWED: OnceLock<bool> = OnceLock::new();

/// Set the storage path. Called once from `main()`.
pub fn set_storage_path(path: PathBuf) {
    STORAGE_PATH
        .set(path)
        .expect_log("iskin_config::set_storage_path called more than once");
}

/// Set storage path if not already set. Returns true if newly set.
/// For tests that can't control initialization order.
pub fn try_set_storage_path(path: PathBuf) -> bool {
    STORAGE_PATH.set(path).is_ok()
}

/// Set the workspace path. Called once from `main()`.
pub fn set_workspace_path(path: PathBuf) {
    WORKSPACE_PATH
        .set(path)
        .expect_log("iskin_config::set_workspace_path called more than once");
}

/// Set workspace path if not already set. Returns true if newly set.
/// For tests that can't control initialization order.
pub fn try_set_workspace_path(path: PathBuf) -> bool {
    WORKSPACE_PATH.set(path).is_ok()
}

/// Access the storage path. Panics if not set.
pub fn storage_path() -> &'static PathBuf {
    STORAGE_PATH
        .get()
        .expect_log("iskin_config::set_storage_path must be called at startup")
}

/// Access the workspace path. Panics if not set.
pub fn workspace_path() -> &'static PathBuf {
    WORKSPACE_PATH
        .get()
        .expect_log("iskin_config::set_workspace_path must be called at startup")
}

/// Access the storage path, returning `None` if not set.
pub fn try_storage_path() -> Option<&'static PathBuf> {
    STORAGE_PATH.get()
}

/// Access the workspace path, returning `None` if not set.
pub fn try_workspace_path() -> Option<&'static PathBuf> {
    WORKSPACE_PATH.get()
}

/// Allow or forbid shell execution. Called once from `main()`.
pub fn set_shell_allowed(allowed: bool) {
    SHELL_ALLOWED
        .set(allowed)
        .expect_log("iskin_config::set_shell_allowed called more than once");
}

/// Set the shell policy if not already set. Returns true if newly set.
/// For tests that can't control initialization order.
pub fn try_set_shell_allowed(allowed: bool) -> bool {
    SHELL_ALLOWED.set(allowed).is_ok()
}

/// Whether `run_command` may execute. Defaults to `true` when unset --
/// see [`SHELL_ALLOWED`].
#[must_use]
pub fn shell_allowed() -> bool {
    *SHELL_ALLOWED.get().unwrap_or(&true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_paths_not_set_initially() {
        // These tests share `OnceLock` -- they can't set it since it's
        // a global that can only be set once. Verify the try_ variants
        // return None when unset.
        assert!(try_storage_path().is_none());
        assert!(try_workspace_path().is_none());
    }

    /// One test owns the shell OnceLock: it must set and read in one place,
    /// otherwise test order would decide the outcome.
    #[test]
    fn shell_policy_defaults_to_allowed_then_honours_an_explicit_no() {
        assert!(shell_allowed(), "unset must mean allowed");
        assert!(try_set_shell_allowed(false), "first set wins");
        assert!(!shell_allowed(), "explicit false must be honoured");
        assert!(
            !try_set_shell_allowed(true),
            "the policy is set once per process"
        );
        assert!(!shell_allowed(), "a second set must not override");
    }
}
