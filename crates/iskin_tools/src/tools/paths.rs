//! Path confinement for the file tools.
//!
//! Every path an LLM hands to `read`, `write`, `edit` or `delete` is resolved
//! through [`iskin_env::Env::resolve_safe`] before any filesystem access:
//! symlinks and `..` are collapsed, then the result must sit inside an allowed
//! root. Anything else is rejected with the path named.
//!
//! Two roots are allowed, because the pipeline legitimately works in both:
//!
//! - **workspace** -- the user's project, where code changes land;
//! - **storage** -- IskIn's own state, where every stage reads and writes its
//!   plans, verdicts and reports (`{storage_dir}/state/plan/...`).
//!
//! Relative paths resolve against the workspace (the process enters it at
//! startup); absolute paths are accepted only if they land inside a root --
//! `Path::join` replaces the base for an absolute argument, so the prefix guard
//! is what decides.
//!
//! This bounds accidents, not a determined session: `run_command` runs `sh -c`
//! unconfined, so a shell can still reach anywhere. Confining the file tools
//! keeps a mistyped path from destroying something outside the project.

use std::path::PathBuf;

use iskin_env::Env;
use iskin_types::traits::Environment;

/// Resolve a tool-supplied path, confining it to the workspace or storage root.
pub(crate) fn resolve(path: &str) -> Result<PathBuf, String> {
    resolve_within(path, &configured_roots())
}

/// The roots this process is allowed to touch, in match order.
fn configured_roots() -> Vec<PathBuf> {
    [
        iskin_config::try_workspace_path(),
        iskin_config::try_storage_path(),
    ]
    .into_iter()
    .flatten()
    .cloned()
    .collect()
}

/// Confine `path` to `roots`. Kept separate from the process-wide config so it
/// can be tested against explicit directories.
///
/// With no roots (a library or unit-test process that never called
/// `iskin_config::set_*_path`) the path is returned unchanged: there is nothing
/// to confine it to, and refusing would break every caller that manages its own
/// directories.
fn resolve_within(path: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    if roots.is_empty() {
        return Ok(PathBuf::from(path));
    }

    let mut last_error = None;
    for root in roots {
        match Env::new(root.clone()).resolve_safe(path) {
            Ok(resolved) => return Ok(resolved),
            Err(error) => last_error = Some(error),
        }
    }

    let allowed = roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "path '{path}' is outside the allowed roots ({allowed}): {}",
        last_error.map_or_else(|| "rejected".to_string(), |e| e.to_string())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Roots {
        workspace: tempfile::TempDir,
        storage: tempfile::TempDir,
    }

    fn roots() -> (Roots, Vec<PathBuf>) {
        let workspace = tempfile::TempDir::with_prefix("paths_ws").expect("tempdir");
        let storage = tempfile::TempDir::with_prefix("paths_st").expect("tempdir");
        let list = vec![workspace.path().to_path_buf(), storage.path().to_path_buf()];
        (Roots { workspace, storage }, list)
    }

    #[test]
    fn resolves_a_relative_path_against_the_workspace() {
        let (dirs, list) = roots();
        std::fs::write(dirs.workspace.path().join("code.rs"), "fn main() {}").expect("write");

        let resolved = resolve_within("code.rs", &list).expect("must resolve");
        assert!(resolved.starts_with(dirs.workspace.path().canonicalize().expect("canonical")));
    }

    #[test]
    fn resolves_a_path_that_does_not_exist_yet() {
        // write creates parents, so a brand-new nested path must pass.
        let (_dirs, list) = roots();
        resolve_within("new/nested/file.md", &list).expect("must resolve");
    }

    #[test]
    fn resolves_an_absolute_path_into_storage() {
        // What every stage prompt passes: {storage_dir}/state/plan/...
        let (dirs, list) = roots();
        std::fs::create_dir_all(dirs.storage.path().join("state/plan")).expect("mkdir");
        let plan = dirs.storage.path().join("state/plan/plan.md");

        let resolved = resolve_within(&plan.display().to_string(), &list).expect("must resolve");
        assert!(resolved.starts_with(dirs.storage.path().canonicalize().expect("canonical")));
    }

    #[test]
    fn rejects_an_absolute_path_outside_every_root() {
        let (_dirs, list) = roots();
        let err = resolve_within("/etc/passwd", &list).expect_err("must be rejected");
        assert!(err.contains("outside the allowed roots"), "err: {err}");
    }

    #[test]
    fn rejects_traversal_out_of_the_roots() {
        let (_dirs, list) = roots();
        let err = resolve_within("../../../../etc/passwd", &list).expect_err("must be rejected");
        assert!(err.contains("outside the allowed roots"), "err: {err}");
    }

    #[test]
    fn passes_through_when_no_root_is_configured() {
        let resolved = resolve_within("/anywhere/at/all", &[]).expect("must pass through");
        assert_eq!(resolved, PathBuf::from("/anywhere/at/all"));
    }
}
