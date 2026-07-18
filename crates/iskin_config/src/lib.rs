//! iskin_config — process-wide infrastructure paths (D5, hybrid strategy).
//!
//! Holds the global [`WorkspacePaths`] behind a [`Mutex`]. `main()` calls
//! [`init_paths`] exactly once at startup, before creating any component;
//! every crate that needs a path reads it through [`paths`].
//!
//! Only paths live here. Per-layer LLM settings and limits are behavioral
//! configuration and travel through constructors as `Arc<T>` (D5) — this
//! crate deliberately knows nothing about them.
//!
//! A [`Mutex<Option<WorkspacePaths>>`] (not `OnceLock`) is used so tests
//! can reset the global via [`force_init_paths`] without a process restart.

use std::sync::Mutex;

use iskin_types::config::WorkspacePaths;

/// The one and only workspace paths for this process. Set once by
/// [`init_paths`], read many times by [`paths`].
static PATHS: Mutex<Option<WorkspacePaths>> = Mutex::new(None);

/// Install the process-wide workspace paths. Call exactly once from
/// `main()` before constructing any component.
///
/// # Panics
///
/// Panics if called more than once. Two inits mean two sources of truth for
/// infrastructure paths — a programmer error that must surface immediately
/// (P17), not be silently ignored.
pub fn init_paths(paths: WorkspacePaths) {
    let mut guard = PATHS.lock().expect("iskin_config paths mutex poisoned");
    let already_set = guard.is_some();
    drop(guard);
    if already_set {
        panic!("iskin_config::init_paths called more than once");
    }
    PATHS
        .lock()
        .expect("iskin_config paths mutex poisoned")
        .replace(paths);
}

/// Access the process-wide workspace paths.
///
/// # Panics
///
/// Panics if [`init_paths`] has not run yet. Reading infrastructure paths
/// before startup configuration is loaded is a programmer error (wrong
/// initialization order), caught immediately rather than papered over with
/// a default that would point at the wrong directory (P17).
pub fn paths() -> WorkspacePaths {
    let guard = PATHS.lock().expect("iskin_config paths mutex poisoned");
    let paths = guard.clone();
    drop(guard);
    paths.expect("iskin_config::init_paths must be called at startup before paths()")
}

/// Access the process-wide workspace paths, returning `None` if
/// [`init_paths`] has not been called yet. Use when persistence is
/// best-effort (e.g., transcript saving) and the caller can safely
/// skip when paths are not configured.
pub fn try_paths() -> Option<WorkspacePaths> {
    PATHS
        .lock()
        .expect("iskin_config paths mutex poisoned")
        .clone()
}

/// Overwrite the global paths without checking for prior initialisation.
/// **Only for tests** — production code must use [`init_paths`].
pub fn force_init_paths(paths: WorkspacePaths) {
    *PATHS.lock().expect("iskin_config paths mutex poisoned") = Some(paths);
}

/// Clear the global paths so that [`try_paths`] returns `None`.
/// **Only for tests** — call after `force_init_paths` to prevent other
/// tests from writing transcripts into a stale directory.
pub fn force_reset_paths() {
    *PATHS.lock().expect("iskin_config paths mutex poisoned") = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests share one process-global `Mutex`, so they cannot run in
    // separate `#[test]` functions without racing each other. A single test
    // drives the full lifecycle (read-before-init → init → read → double
    // init) in a deterministic order.
    #[test]
    fn test_init_paths_lifecycle() {
        // 1. Reading before init must panic.
        let read_before_init = std::panic::catch_unwind(paths);
        assert!(
            read_before_init.is_err(),
            "paths() before init_paths() must panic"
        );

        // 2. First init installs the value.
        let expected = WorkspacePaths {
            config_dir: "/tmp/iskin-test".into(),
            data_dir: "/tmp/iskin-test/data".into(),
            project_dir: "/tmp/iskin-test/project".into(),
            prompts_dir: "/tmp/iskin-test/prompts".into(),
        };
        init_paths(expected.clone());

        // 3. paths() now reads the installed value back.
        assert_eq!(paths(), expected);

        // 4. A second init must panic.
        let second_init = std::panic::catch_unwind(|| {
            init_paths(WorkspacePaths::default());
        });
        assert!(second_init.is_err(), "second init_paths() call must panic");

        // 5. The original value survives the failed second init.
        assert_eq!(paths(), expected);
    }
}
