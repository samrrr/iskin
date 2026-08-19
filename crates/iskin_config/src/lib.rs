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
}
